use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::cache_profile;
use crate::json_file::JsonFile;
use crate::native_chat::{native_status, read_thread};
use crate::native_profile::{string, thread};
use crate::native_runtime::{Connected, Context, required};
use crate::native_worktree_activity::source_guard;
use crate::source_paths::SourcePaths;

mod document;

/// Manages native browser settings for sources that explicitly share the host filesystem.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let owner = if method == "browserPermissions.reload" {
        request
    } else {
        &request["context"]
    };
    let id = string(&owner["sourceId"])
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| invalid("BROWSER_INVALID: An explicit source is required."))?;
    let source = Source::select(&context.cache, Some(id), &context.settings)?;
    if !source.has_local_access() {
        return Err(invalid(
            "BROWSER_UNSUPPORTED: Browser settings require a source with local file access.",
        ));
    }
    let _guard = source_guard(context, id, method == "browserPermissions.reload")?;
    let db = cache_profile::read(&context.cache).map_err(io::Error::other)?;
    if method == "browserPermissions.reload" {
        return reload(context, &db, id);
    }
    let thread = session(&db, id, owner.get("threadId"))?;
    let client = context.connect(Some(id), false, false, false)?;
    client.verify_current(&db)?;
    let directory = browser_directory(&client)?;
    let global_path = directory.join("config.toml");
    let file = match thread {
        Some(thread) => directory.join("sessions").join(format!("{thread}.toml")),
        None => global_path.clone(),
    };
    let global = thread
        .map(|_| document::read(&global_path).map(|file| file.summary))
        .transpose()?;
    let mut snapshot = document::read(&file)?;
    if method == "browserPermissions.change" {
        let revision = required(request, "revision")?;
        check_revision(&snapshot, revision)?;
        document::check_parents(&file)?;
        let lock = JsonFile::new(&directory, "opencodexui-browser-permissions.json").open_lock()?;
        lock.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => invalid(
                "BROWSER_CONFLICT: Browser permissions are being saved by another instance.",
            ),
            std::fs::TryLockError::Error(error) => error,
        })?;
        session(&db, id, owner.get("threadId"))?;
        client.verify_current(&db)?;
        snapshot = document::read(&file)?;
        check_revision(&snapshot, revision)?;
        let content = document::change(
            snapshot.content.as_deref().unwrap_or_default(),
            &request["change"],
        )?;
        document::write(&file, &snapshot, &content)?;
        snapshot = document::read(&file)?;
    }
    Ok(json!({"context":{"sourceId":id,"threadId":thread},"file":snapshot.summary,"global":global}))
}

/// Requires an explicit source and permits only source-owned, single-component session names.
fn session<'a>(
    db: &Connection,
    source: &str,
    value: Option<&'a Value>,
) -> io::Result<Option<&'a str>> {
    if value == Some(&Value::Null) {
        return Ok(None);
    }
    let id = value
        .and_then(string)
        .filter(|id| {
            id.len() <= 128
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
        .ok_or_else(|| invalid("BROWSER_INVALID: Invalid browser session identifier."))?;
    if !thread(db, id)?.is_some_and(|thread| thread["sourceId"] == source) {
        return Err(invalid(
            "BROWSER_INVALID: Conversation unavailable or its source changed.",
        ));
    }
    Ok(Some(id))
}

/// Locates the browser directory using the app-server's base user layer and its actual host home.
fn browser_directory(client: &Connected<'_>) -> io::Result<PathBuf> {
    let response = client.call("opencodex/config/read", json!({"includeLayers":true}))?;
    let path = response["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|layer| layer["name"]["type"] == "user" && layer["name"]["profile"].is_null())
        .and_then(|layer| string(&layer["name"]["file"]))
        .map(Path::new)
        .filter(|file| {
            client.paths == SourcePaths::Host
                && file.is_absolute()
                && file.file_name().is_some_and(|name| name == "config.toml")
        })
        .ok_or_else(|| {
            invalid(
                "BROWSER_UNSUPPORTED: Codex did not expose an accessible user configuration path.",
            )
        })?;
    client.paths.validate(&path.to_string_lossy())?;
    let home = path
        .parent()
        .expect("absolute configuration has a parent")
        .canonicalize()?;
    Ok(PathBuf::from(crate::native_git_worktrees::lexical_absolute(&home)?).join("browser"))
}

/// Refuses to reload Codex while it owns a live conversation or pending workspace execution.
fn reload(context: &Context, db: &Connection, source: &str) -> io::Result<Value> {
    let has_execution = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_execution_reservations
        WHERE source_id=?1 AND state<>'completed')",
            [source],
            |row| row.get::<_, bool>(0),
        )
        .map_err(io::Error::other)?;
    if has_execution {
        return Err(invalid(
            "BROWSER_BUSY: Wait for active turns before reloading Codex.",
        ));
    }
    if let Some(client) = context.ready(source)? {
        require_no_live_turns(&client)?;
    }
    context.connect(Some(source), true, true, false)?;
    Ok(Value::Null)
}

/// Visits all loaded conversations before stopping the source generation.
fn require_no_live_turns(client: &Connected<'_>) -> io::Result<()> {
    let mut cursor = Value::Null;
    let mut seen = BTreeSet::new();
    loop {
        let loaded = client.call(
            "opencodex/thread/loaded/list",
            json!({"limit":100,"cursor":cursor}),
        )?;
        let ids = loaded["data"]
            .as_array()
            .ok_or_else(|| invalid("BROWSER_BUSY: Could not verify the source's active turns."))?;
        for id in ids {
            let id = string(id).ok_or_else(|| {
                invalid("BROWSER_BUSY: Could not verify the source's active turns.")
            })?;
            let response = read_thread(&client, id)?;
            if response["thread"]["id"] != id
                || !matches!(
                    native_status(&response["thread"]),
                    "idle" | "notLoaded" | "systemError"
                )
            {
                return Err(invalid(
                    "BROWSER_BUSY: Wait for active turns before reloading Codex.",
                ));
            }
        }
        match loaded.get("nextCursor") {
            Some(Value::Null) => return Ok(()),
            Some(Value::String(next)) if !next.is_empty() && seen.insert(next.clone()) => {
                cursor = json!(next)
            }
            _ => {
                return Err(invalid(
                    "BROWSER_BUSY: Could not verify the source's active turns.",
                ));
            }
        }
    }
}

/// Checks an editor revision without rewriting changes made by another client or outside the app.
fn check_revision(document: &document::Document, revision: &str) -> io::Result<()> {
    if document.summary["revision"] != revision {
        return Err(invalid(
            "BROWSER_CONFLICT: Permissions changed. Refresh before saving.",
        ));
    }
    Ok(())
}
