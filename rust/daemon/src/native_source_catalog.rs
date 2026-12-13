use std::io;
use std::path::Path;

use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_catalog::{self, Source, connection_key};
use crate::application_wire::invalid;
use crate::native_profile::write_connection;
use crate::native_runtime::{Context, report_source_ready, required, snapshots, source_snapshots};
use crate::native_worktree_activity::source_guard;
use crate::source_launch::validate_remote;

/// Configures WSL and SSH sources in the same catalogue the compatibility backend reads.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    match method {
        "sources.create" => create(context, request),
        "sources.update" => update(context, request),
        "sources.delete" => delete(context, request),
        _ => Err(invalid("Unknown source catalogue operation.")),
    }
}

/// Keeps the last successful remote handshake visible after a desktop restart.
pub(crate) fn record_connection(cache: &Path, source: &Source) -> io::Result<()> {
    let mut db = write_connection(cache)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    source.verify_current(&tx)?;
    tx.execute(
        "UPDATE sources SET last_detected_codex_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'),
        last_detection_error=NULL WHERE id=?",
        [&source.id],
    )
    .map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)
}

/// Saves a validated source before attempting its first connection.
fn create(context: &Context, request: &Value) -> io::Result<Value> {
    let kind = required(request, "kind")?;
    let settings = normalize(kind, &Value::Null, &request["settings"])?;
    let id = Uuid::new_v4().to_string();
    let name = display_name(&request["name"])?;
    let db = write_connection(&context.cache)?;
    db.execute("INSERT INTO sources(id,kind,name,settings,created_at,updated_at)
        VALUES(?1,?2,?3,?4,strftime('%Y-%m-%dT%H:%M:%fZ','now'),strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        params![id,kind,name,settings.to_string()]).map_err(io::Error::other)?;
    // Saving a configuration is useful even when its engine cannot currently connect.
    let _ = context.connect(Some(&id), true, false, false);
    publish(context, &id, false)
}

/// Applies a partial edit while isolating conversations from a replaced endpoint.
fn update(context: &Context, request: &Value) -> io::Result<Value> {
    let id = required(request, "sourceId")?;
    let _guard = source_guard(context, id, true)?;
    let source = remote_source(context, id)?;
    let patch = &request["patch"];
    if !patch.is_object() {
        return Err(invalid("Invalid source settings patch."));
    }
    let name = patch.get("name").map(optional_text).transpose()?.flatten();
    let settings = normalize(&source.kind, &source.settings, &patch["settings"])?;
    let replaced = connection_key(&source.kind, &settings) != source.connection_key();
    let mut db = write_connection(&context.cache)?;
    let reopen = if replaced {
        require_no_work(&db, id)?;
        let phase = snapshots(context, std::slice::from_ref(&source))?;
        let running = phase[0]["isActive"] == true;
        if running {
            context.stop_source(id, false)?;
        }
        phase[0]["manuallyStopped"] != true
    } else {
        false
    };
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    source.verify_current(&tx)?;
    let latest: String = tx
        .query_row("SELECT settings FROM sources WHERE id=?", [id], |row| {
            row.get(0)
        })
        .map_err(io::Error::other)?;
    let latest: Value = serde_json::from_str(&latest).unwrap_or(Value::Null);
    let settings = normalize(&source.kind, &latest, &patch["settings"])?;
    if replaced {
        detach(&tx, id)?;
        tx.execute("DELETE FROM model_catalogs WHERE source_id=?", [id])
            .map_err(io::Error::other)?;
    }
    tx.execute("UPDATE sources SET name=COALESCE(?2,name),settings=?3,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'),
        last_detected_codex_version=CASE WHEN ?4 THEN NULL ELSE last_detected_codex_version END,
        last_detected_codex_at=CASE WHEN ?4 THEN NULL ELSE last_detected_codex_at END,
        last_detection_error=CASE WHEN ?4 THEN NULL ELSE last_detection_error END WHERE id=?1",
        params![id,name,settings.to_string(),replaced]).map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)?;
    if reopen {
        let _ = context.connect(Some(id), true, false, false);
    }
    publish(context, id, replaced)
}

/// Removes a configured connection and keeps its projects and conversations readable offline.
fn delete(context: &Context, request: &Value) -> io::Result<Value> {
    let id = required(request, "sourceId")?;
    if Source::select(&context.cache, None, &context.settings).is_ok_and(|source| source.id == id) {
        return Err(invalid("Default source cannot be deleted."));
    }
    let _guard = source_guard(context, id, true)?;
    let source = remote_source(context, id)?;
    let mut db = write_connection(&context.cache)?;
    require_no_work(&db, id)?;
    context.stop_source(id, false)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    source.verify_current(&tx)?;
    detach(&tx, id)?;
    tx.execute("DELETE FROM sources WHERE id=?", [id])
        .map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)?;
    let sources = Source::list(&context.cache)?;
    report_source_ready(context, &sources)?;
    publish_projects(context)?;
    Ok(json!({"ok":true}))
}

/// Requires an existing supported source without reconciling or orphaning another backend's work.
fn remote_source(context: &Context, id: &str) -> io::Result<Source> {
    let source = Source::select(&context.cache, Some(id), &context.settings)?;
    if !source.is_remote() {
        return Err(invalid("This source editor supports WSL and SSH sources."));
    }
    Ok(source)
}

/// Refuses to detach an endpoint that still owns execution or worktree recovery records.
fn require_no_work(db: &Connection, source: &str) -> io::Result<()> {
    let busy: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_execution_reservations WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_transitions WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_creations WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_moves WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_removals WHERE source_id=?1)",
            [source],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if busy {
        return Err(invalid(
            "Reconcile the source's workspace operations before changing its connection.",
        ));
    }
    Ok(())
}

/// Retains all durable project, thread and turn identities while freeing the old endpoint's path keys.
fn detach(db: &Connection, source: &str) -> io::Result<()> {
    require_no_work(db, source)?;
    let retired_key = format!("orphan-{}", Uuid::new_v4());
    db.execute(
        "UPDATE project_workspaces SET source_id=NULL,source_key=?2 WHERE source_id=?1",
        params![source, retired_key],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "UPDATE projects SET source_id=NULL,source_key=?2 WHERE source_id=?1",
        params![source, retired_key],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "UPDATE threads SET source_id=NULL WHERE source_id=?1",
        [source],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

/// Emits the configured source and any project changes through the normal desktop events.
fn publish(context: &Context, id: &str, projects_changed: bool) -> io::Result<Value> {
    let sources = Source::list(&context.cache)?;
    report_source_ready(context, &sources)?;
    if projects_changed {
        publish_projects(context)?;
    }
    let source = sources
        .into_iter()
        .find(|source| source.id == id)
        .ok_or_else(|| invalid("The Codex source is no longer configured."))?;
    Ok(source_snapshots(context, &[source])?[0].clone())
}

/// Refreshes source ownership in navigation without discarding orphaned projects.
fn publish_projects(context: &Context) -> io::Result<()> {
    context.emit(json!({"type":"projects.updated","projects":application_catalog::projects(&context.cache)?}))
}

/// Normalizes the existing SQLite settings shape for the requested transport.
fn normalize(kind: &str, previous: &Value, patch: &Value) -> io::Result<Value> {
    if !patch.is_null() && !patch.is_object() {
        return Err(invalid("Invalid Codex source settings."));
    }
    let field = |key| patch.get(key).unwrap_or(&previous[key]);
    let color = field("color")
        .as_str()
        .filter(|color| {
            matches!(
                *color,
                "blue" | "indigo" | "purple" | "pink" | "red" | "orange" | "amber" | "teal"
            )
        })
        .unwrap_or("blue");
    let command = optional_text(field("codexCommand"))?.unwrap_or("codex");
    let settings = match kind {
        "wsl" => {
            json!({"color":color,"codexCommand":command,"distro":optional_text(field("distro"))?})
        }
        "ssh" => json!({"color":color,"codexCommand":command,"host":optional_text(field("host"))?,
            "user":optional_text(field("user"))?,"port":field("port"),"identityFile":optional_text(field("identityFile"))?}),
        _ => return Err(invalid("This source editor supports WSL and SSH sources.")),
    };
    validate_remote(kind, &settings)?;
    Ok(settings)
}

/// Returns an optional literal text setting after applying the desktop's whitespace normalization.
fn optional_text(value: &Value) -> io::Result<Option<&str>> {
    match value {
        Value::Null => Ok(None),
        Value::String(value) if !value.contains('\0') => {
            Ok(Some(value.trim()).filter(|value| !value.is_empty()))
        }
        _ => Err(invalid("Expected a source setting to be text.")),
    }
}

/// Uses the same fallback name for empty source labels as the compatibility backend.
fn display_name(value: &Value) -> io::Result<&str> {
    Ok(optional_text(value)?.unwrap_or("Codex"))
}
