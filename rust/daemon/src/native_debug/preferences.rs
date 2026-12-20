use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::cache_profile;
use crate::json_file::JsonFile;
use crate::native_profile::write_connection;
use crate::native_runtime::{Context, required};

use super::configuration::Configuration;

/// Keeps the persisted catalogue in the desktop DTO, including fields owned by newer backends.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Preferences {
    pub configurations: Vec<Value>,
    pub breakpoints: Vec<Value>,
    pub watches: Vec<String>,
}

/// Imports old settings when present, then reads a single SQLite snapshot of all preferences.
pub(super) fn read(context: &Context) -> io::Result<Preferences> {
    import_settings(context)?;
    let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
    let snapshot = database.unchecked_transaction().map_err(io::Error::other)?;
    read_snapshot(&snapshot)
}

/// Applies a single preference mutation and returns the committed state from that transaction.
pub(super) fn apply(context: &Context, action: &Value) -> io::Result<Preferences> {
    import_settings(context)?;
    let mut database = write_connection(&context.cache)?;
    let tx = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    match action["kind"].as_str() {
        Some("saveConfiguration") => {
            let raw = &action["configuration"];
            Configuration::parse(raw)?;
            authorize(context, &tx, &raw["context"])?;
            tx.execute("INSERT INTO debug_configurations (id, context_key, data_json) VALUES (?1, ?2, ?3)
                ON CONFLICT(id) DO UPDATE SET context_key=excluded.context_key, data_json=excluded.data_json",
                params![required(raw,"id")?, key(&raw["context"]), raw.to_string()]).map_err(io::Error::other)?;
        }
        Some("deleteConfiguration") => {
            tx.execute(
                "DELETE FROM debug_configurations WHERE id=?1",
                [required(action, "id")?],
            )
            .map_err(io::Error::other)?;
        }
        Some("breakpoints") => replace_breakpoints(context, &tx, action)?,
        Some("watches") => replace_watches(&tx, &action["expressions"])?,
        _ => return Err(invalid("Invalid debug settings operation.")),
    }
    let preferences = read_snapshot(&tx)?;
    tx.commit().map_err(io::Error::other)?;
    Ok(preferences)
}

/// Validates the exact stored source, project, workspace and captured local path.
pub(super) fn authorize(context: &Context, db: &Connection, selected: &Value) -> io::Result<()> {
    let id = required(selected, "workspaceId")?;
    let project = required(selected, "projectId")?;
    let source = required(selected, "sourceId")?;
    let path = required(selected, "workspacePath")?;
    let owns: bool = db.query_row("SELECT EXISTS(
        SELECT 1 FROM project_workspaces w JOIN projects p ON p.id=w.project_id
        WHERE w.id=?1 AND p.id=?2 AND w.source_id=?3 AND p.source_id=w.source_id AND w.path=?4
        AND w.removed_at IS NULL AND p.kind='project'
        AND NOT EXISTS (SELECT 1 FROM workspace_moves m WHERE m.workspace_id=w.id OR (m.primary_snapshot IS NOT NULL AND m.project_id=p.id))
        AND NOT EXISTS (SELECT 1 FROM workspace_removals r WHERE r.workspace_id=w.id
            AND (r.deferred_state IS NULL OR r.deferred_state='processing'))
    )", params![id, project, source, path], |row| row.get(0)).map_err(io::Error::other)?;
    if !owns {
        return Err(invalid(
            "Workspace context changed. Recreate the debug configuration.",
        ));
    }
    let source = Source::select(&context.cache, Some(source), &context.settings)?;
    if source.kind != "local" {
        return Err(invalid(
            "Debug currently supports host-local sources only (no WSL, Docker or remote).",
        ));
    }
    Ok(())
}

/// Encodes all four dimensions with the same key used by the existing TS repository.
pub(super) fn key(value: &Value) -> String {
    json!([
        value["sourceId"],
        value["projectId"],
        value["workspaceId"],
        value["workspacePath"]
    ])
    .to_string()
}

/// Compares contexts exactly so a moved path cannot inherit stale debug ownership.
pub(super) fn same_context(left: &Value, right: &Value) -> bool {
    ["sourceId", "projectId", "workspaceId", "workspacePath"]
        .into_iter()
        .all(|field| left[field] == right[field])
}

/// Replaces only the selected workspace's breakpoints after validating the whole batch.
fn replace_breakpoints(context: &Context, db: &Connection, action: &Value) -> io::Result<()> {
    let selected = &action["context"];
    authorize(context, db, selected)?;
    let values = action["breakpoints"]
        .as_array()
        .ok_or_else(|| invalid("Invalid workspace breakpoint."))?;
    if values.len() > 500 {
        return Err(invalid(
            "At most 500 breakpoints per workspace are supported.",
        ));
    }
    for entry in values {
        let valid = same_context(&entry["context"], selected)
            && entry["id"].as_str().is_some_and(|id| !id.is_empty())
            && entry["path"].as_str().is_some_and(|path| {
                !path.is_empty()
                    && !path.contains('\0')
                    && !Path::new(path).has_root()
                    && !path.split(['/', '\\']).any(|component| component == "..")
            })
            && entry["line"].as_u64().is_some_and(|line| line > 0);
        if !valid {
            return Err(invalid("Invalid workspace breakpoint."));
        }
    }
    let key = key(selected);
    db.execute("DELETE FROM debug_breakpoints WHERE context_key=?1", [&key])
        .map_err(io::Error::other)?;
    let mut insert = db
        .prepare("INSERT INTO debug_breakpoints (context_key, id, data_json) VALUES (?1, ?2, ?3)")
        .map_err(io::Error::other)?;
    for entry in values {
        insert
            .execute(params![key, entry["id"].as_str(), entry.to_string()])
            .map_err(io::Error::other)?;
    }
    Ok(())
}

/// Stores the first fifty unique, ordered watch expressions.
fn replace_watches(db: &Connection, expressions: &Value) -> io::Result<()> {
    let values = expressions
        .as_array()
        .ok_or_else(|| invalid("Expected watch expressions."))?;
    let mut expressions = Vec::new();
    let mut seen = BTreeSet::new();
    for value in values {
        let expression = value
            .as_str()
            .ok_or_else(|| invalid("Expected a watch expression."))?
            .trim();
        if !expression.is_empty() && seen.insert(expression) {
            expressions.push(expression);
        }
    }
    db.execute("DELETE FROM debug_watches", [])
        .map_err(io::Error::other)?;
    let mut insert = db
        .prepare("INSERT INTO debug_watches (expression, position) VALUES (?1, ?2)")
        .map_err(io::Error::other)?;
    for (position, expression) in expressions.into_iter().take(50).enumerate() {
        insert
            .execute(params![expression, position as i64])
            .map_err(io::Error::other)?;
    }
    Ok(())
}

/// Reads the same ordering as the legacy repository, independently of other writers.
fn read_snapshot(db: &Connection) -> io::Result<Preferences> {
    let read = |sql| -> io::Result<Vec<String>> {
        let mut query = db.prepare(sql).map_err(io::Error::other)?;
        query
            .query_map([], |row| row.get(0))
            .map_err(io::Error::other)?
            .collect::<Result<_, _>>()
            .map_err(io::Error::other)
    };
    let decode = |rows: Vec<String>| {
        rows.into_iter()
            .map(|row| serde_json::from_str(&row).map_err(io::Error::other))
            .collect::<io::Result<Vec<Value>>>()
    };
    Ok(Preferences {
        configurations: decode(read(
            "SELECT data_json FROM debug_configurations ORDER BY rowid",
        )?)?,
        breakpoints: decode(read(
            "SELECT data_json FROM debug_breakpoints ORDER BY rowid",
        )?)?,
        watches: read("SELECT expression FROM debug_watches ORDER BY position, rowid")?,
    })
}

/// Removes the old section only after the numbered data and idempotency marker have committed.
fn import_settings(context: &Context) -> io::Result<()> {
    let profile = Path::new(required(&context.options, "userDataPath")?);
    let settings = JsonFile::new(profile, "settings.json");
    if settings
        .read()
        .and_then(|saved| saved.get("debug").cloned())
        .is_none()
    {
        return Ok(());
    }
    let lock = settings.open_lock()?;
    lock.lock()?;
    let Some(mut saved) = settings.read_checked()? else {
        return Ok(());
    };
    let Some(legacy) = saved.get("debug") else {
        return Ok(());
    };
    let mut db = write_connection(&context.cache)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let imported: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM debug_imports WHERE name='settings-json')",
            [],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if !imported {
        import_rows(
            &tx,
            serde_json::from_value(legacy.clone()).map_err(io::Error::other)?,
        )?;
        tx.execute(
            "INSERT INTO debug_imports (name) VALUES ('settings-json')",
            [],
        )
        .map_err(io::Error::other)?;
    }
    let _preferences = read_snapshot(&tx)?;
    tx.commit().map_err(io::Error::other)?;
    saved.as_object_mut().unwrap().remove("debug");
    settings.write(&saved)
}

/// Retains existing records on conflicts, including records saved by the Node backend.
fn import_rows(db: &Connection, preferences: Preferences) -> io::Result<()> {
    for configuration in preferences.configurations {
        db.execute("INSERT INTO debug_configurations (id, context_key, data_json) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
            params![required(&configuration,"id")?, key(&configuration["context"]), configuration.to_string()]).map_err(io::Error::other)?;
    }
    for breakpoint in preferences.breakpoints {
        db.execute("INSERT INTO debug_breakpoints (context_key, id, data_json) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
            params![key(&breakpoint["context"]), required(&breakpoint,"id")?, breakpoint.to_string()]).map_err(io::Error::other)?;
    }
    for (position, expression) in preferences.watches.into_iter().enumerate() {
        db.execute("INSERT INTO debug_watches (expression, position) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
            params![expression, position as i64]).map_err(io::Error::other)?;
    }
    Ok(())
}
