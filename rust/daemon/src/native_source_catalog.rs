use std::io;

use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_catalog::{self, Source, connection_key, endpoint_key};
use crate::application_wire::invalid;
use crate::native_profile::write_connection;
use crate::native_runtime::{Context, report_source_ready, required, snapshots, source_snapshots};
use crate::native_source_detection;
use crate::native_worktree_activity::source_guard;
use crate::source_launch::validate_settings;
use crate::source_resources::Policy;

/// Configures source transports in the same catalogue the compatibility backend reads.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    match method {
        "sources.create" => create(context, request),
        "sources.update" => update(context, request),
        "sources.delete" => delete(context, request),
        _ => Err(invalid("Unknown source catalogue operation.")),
    }
}

/// Saves a validated source before attempting its first connection.
fn create(context: &Context, request: &Value) -> io::Result<Value> {
    let kind = required(request, "kind")?;
    let settings = normalize(kind, &Value::Null, &request["settings"])?;
    require_resource_support(&request["settings"])?;
    let id = Uuid::new_v4().to_string();
    let name = display_name(&request["name"])?;
    let db = write_connection(&context.cache)?;
    db.execute("INSERT INTO sources(id,kind,name,settings,created_at,updated_at)
        VALUES(?1,?2,?3,?4,strftime('%Y-%m-%dT%H:%M:%fZ','now'),strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        params![id,kind,name,settings.to_string()]).map_err(io::Error::other)?;
    native_source_detection::refresh(context, &id)?;
    // Saving a configuration is useful even when its engine cannot currently connect.
    let _ = context.connect(Some(&id), true, false, false);
    publish(context, &id, false)
}

/// Applies a partial edit while isolating conversations from a replaced endpoint.
fn update(context: &Context, request: &Value) -> io::Result<Value> {
    let id = required(request, "sourceId")?;
    let _guard = source_guard(context, id, true)?;
    let source = Source::select(&context.cache, Some(id), &context.settings)?;
    let patch = &request["patch"];
    if !patch.is_object() {
        return Err(invalid("Invalid source settings patch."));
    }
    let name = patch.get("name").map(optional_text).transpose()?.flatten();
    let kind = match patch["settings"]["commandMode"].as_str() {
        Some("auto") => "local",
        Some("custom") => "custom",
        _ => &source.kind,
    };
    let settings = normalize(kind, &source.settings, &patch["settings"])?;
    require_resource_support(&patch["settings"])?;
    let restart = connection_key(kind, &settings) != source.connection_key();
    let replaced = endpoint_key(kind, &settings) != endpoint_key(&source.kind, &source.settings);
    let mut db = write_connection(&context.cache)?;
    let reopen = if restart {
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
    let settings = normalize(kind, &latest, &patch["settings"])?;
    if restart {
        require_no_work(&tx, id)?;
    }
    if replaced {
        detach(&tx, id)?;
        tx.execute("DELETE FROM model_catalogs WHERE source_id=?", [id])
            .map_err(io::Error::other)?;
    }
    tx.execute("UPDATE sources SET kind=?2,name=COALESCE(?3,name),settings=?4,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'),
        last_detected_codex_version=CASE WHEN ?5 THEN NULL ELSE last_detected_codex_version END,
        last_detected_codex_at=CASE WHEN ?5 THEN NULL ELSE last_detected_codex_at END,
        last_detection_error=CASE WHEN ?5 THEN NULL ELSE last_detection_error END WHERE id=?1",
        params![id,kind,name,settings.to_string(),replaced]).map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)?;
    native_source_detection::refresh(context, id)?;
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
    let source = Source::select(&context.cache, Some(id), &context.settings)?;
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
    let mut snapshot = source_snapshots(context, std::slice::from_ref(&source))?[0].clone();
    native_source_detection::resolve_command(context, &source, &mut snapshot);
    snapshot["commandCandidates"] = native_source_detection::candidates()?;
    Ok(snapshot)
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
    if kind != "local" && patch.get("resources").is_some() {
        return Err(invalid(
            "Resource controls are supported only for local sources.",
        ));
    }
    let settings = match kind {
        "local" | "custom" => {
            let mut settings = json!({"color":color,"openFolderCommand":optional_text(field("openFolderCommand"))?,
                "openFileCommand":optional_text(field("openFileCommand"))?});
            if kind == "custom" {
                settings["commandMode"] = json!("custom");
                settings["command"] = json!(optional_text(field("command"))?);
                settings["hasLocalAccess"] = json!(field("hasLocalAccess") == true);
            } else {
                settings["commandMode"] = json!("auto");
                settings["command"] = Value::Null;
                if let Some(resources) = patch.get("resources") {
                    settings["resources"] = json!(Policy::parse(resources)?);
                } else if !previous["resources"].is_null() {
                    settings["resources"] = previous["resources"].clone();
                }
            }
            settings
        }
        "wsl" => {
            json!({"color":color,"codexCommand":optional_text(field("codexCommand"))?.unwrap_or("codex"),
            "distro":optional_text(field("distro"))?})
        }
        "ssh" => {
            json!({"color":color,"codexCommand":optional_text(field("codexCommand"))?.unwrap_or("codex"),
            "host":optional_text(field("host"))?,
            "user":optional_text(field("user"))?,"port":field("port"),"identityFile":optional_text(field("identityFile"))?})
        }
        _ => return Err(invalid("Invalid Codex source transport.")),
    };
    validate_settings(kind, &settings)?;
    Ok(settings)
}

/// Tests requested host controls before taking or holding a SQLite writer transaction.
fn require_resource_support(settings: &Value) -> io::Result<()> {
    if let Some(resources) = settings.get("resources") {
        Policy::parse(resources)?.require_supported()?;
    }
    Ok(())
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
