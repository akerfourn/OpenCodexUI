use std::collections::BTreeMap;
use std::io;

use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::application_catalog::{self, Source};
use crate::application_wire::invalid;
use crate::native_chat::merge_display;
use crate::native_chat_catalog::list_entries;
use crate::native_chat_mapping as mapping;
use crate::native_profile::{self, string, write_connection};
use crate::native_runtime::{Context, report_source_ready};
use crate::{native_projects, native_workspace, source_files};

/// Imports projects observed in the requested source catalogues and retains existing offline metadata.
pub(crate) fn execute(context: &Context, request: &Value) -> io::Result<Value> {
    let requested = string(&request["sourceId"]);
    let sources = match requested {
        Some(id) => vec![Source::select(&context.cache, Some(id), &context.settings)?],
        None => Source::list(&context.cache)?,
    };
    for source in sources
        .iter()
        .filter(|source| requested.is_some() || source.paths().is_ok())
    {
        if let Err(error) = sync_one(context, source) {
            if requested.is_some() {
                return Err(error);
            }
            context.emit(json!({"type":"error","requestType":"sources.sync","sourceId":source.id,"message":error.to_string()}))?;
        }
    }
    let projects = application_catalog::projects(&context.cache)?;
    context.emit(json!({"type":"projects.updated","projects":projects}))?;
    report_source_ready(context, &Source::list(&context.cache)?)?;
    Ok(projects)
}

/// Collects directory evidence before starting the shared SQLite writer transaction.
fn sync_one(context: &Context, source: &Source) -> io::Result<()> {
    let client = context.connect(Some(&source.id), false, false, false)?;
    let mut db = write_connection(&context.cache)?;
    source.verify_current(&db)?;
    let entries = list_entries(&client, json!({"archived":false,"sortBy":"updatedAt"}))?;
    let mut candidates: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for entry in entries {
        if string(&entry["id"]).is_none()
            || entry["parentThreadId"].is_string()
            || !entry["subAgentSource"].is_null()
        {
            continue;
        }
        if let Some(path) = string(&entry["projectPath"]) {
            candidates.entry(path.into()).or_default().push(entry);
        }
    }
    let available = candidates
        .into_iter()
        .filter(|(path, _)| source_files::require_directory(&client, path).is_ok())
        .collect::<Vec<_>>();
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    source.verify_current(&tx)?;
    for (path, entries) in available {
        register(&tx, source, &path, &entries)?;
    }
    tx.commit().map_err(io::Error::other)
}

/// Registers untracked paths without assigning a pending worktree or another source's thread.
fn register(db: &Connection, source: &Source, path: &str, entries: &[Value]) -> io::Result<()> {
    let registered = native_projects::registered_path(db, source, path)?;
    let path = &registered;
    let owned: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM project_workspaces
        WHERE source_key=?1 AND path=?2 AND removed_at IS NULL)",
            params![source.id, path],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if !owned {
        let other: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM projects
            WHERE source_key=?1 AND path=?2 AND (kind<>'project' OR source_id IS NOT ?1))",
                params![source.id, path],
                |row| row.get(0),
            )
            .map_err(io::Error::other)?;
        if other {
            return Ok(());
        }
        native_projects::persist(db, source, path)?;
    }
    for entry in entries {
        let id = string(&entry["id"])
            .ok_or_else(|| invalid("The source returned a conversation without an ID."))?;
        let cached = native_profile::thread(db, id)?;
        if cached
            .as_ref()
            .is_some_and(|thread| thread["sourceId"] != source.id)
        {
            continue;
        }
        let Ok(workspace) =
            native_workspace::index_workspace(db, &source.id, path, cached.as_ref().map(|_| id))
        else {
            continue;
        };
        let mut thread = mapping::thread(
            db,
            entry,
            &source.id,
            &Value::Null,
            &Value::Null,
            false,
            true,
        );
        if let Some(cached) = &cached {
            merge_display(&mut thread, cached);
        }
        native_profile::write_thread(db, &workspace, &thread)?;
    }
    Ok(())
}
