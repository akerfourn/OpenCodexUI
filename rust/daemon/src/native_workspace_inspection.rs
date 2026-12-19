use std::io;
use std::path::Path;

use opencodex_files::Failure;
use opencodex_files::workspace_measurements::{DiskUsage, change_fingerprint, disk_usage};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::actions::available;
use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_git_worktrees::{is_checkout_root, literal_directory};
use crate::native_runtime::{Connected, Context, required};
use crate::native_tools::Git;
use crate::native_workspace_files::exchange_with_source;
use crate::native_worktree_activity::{
    Measurement, measurement_slot, observation_guard, source_guard,
};
use crate::source_paths::SourcePaths;

const INVENTORY_CAP: usize = 2 * 1024 * 1024;
const FILE_INVENTORY: &[&str] = &[
    "ls-files",
    "--cached",
    "--others",
    "--exclude-standard",
    "-z",
];

/// Measures one verified checkout in the filesystem of its source.
pub(super) fn disk(context: &Context, db: &Connection, input: &Value) -> io::Result<Value> {
    let source_id = required(input, "sourceId")?;
    let _activity = source_guard(context, source_id, false)?;
    let (source, path) = target(context, db, input, source_id)?;
    let _slot = measurement_slot(context, source_id, Measurement::DiskUsage)?;
    let usage: DiskUsage = if source.is_remote() {
        let client = context.connect(Some(source_id), false, false, false)?;
        observe_source(
            context,
            &client,
            json!({"type":"workspaceDiskUsage","path":path}),
            || verify_target(db, input, &source).and_then(|()| client.verify_current(db)),
        )?
    } else {
        disk_usage(Path::new(path))?
    };
    verify_target(db, input, &source)?;
    Ok(json!({
        "projectId":input["projectId"],"workspaceId":input["workspaceId"],"sourceId":source_id,
        "workspacePath":path,"measuredAt":now(db)?,"logicalBytes":usage.logical_bytes,
        "allocatedBytes":usage.allocated_bytes,"fileCount":usage.file_count,"skippedLinks":usage.skipped_links,
        "unreadableEntries":usage.unreadable_entries,"complete":usage.complete,"limitReached":usage.limit_reached
    }))
}

/// Captures source Git and file metadata before comparing and publishing the baseline.
pub(super) fn changes(context: &Context, db: &mut Connection, input: &Value) -> io::Result<Value> {
    let source_id = required(input, "sourceId")?;
    let _activity = source_guard(context, source_id, false)?;
    let (source, path) = target(context, db, input, source_id)?;
    let _observation = observation_guard(context, required(input, "workspaceId")?)?;
    let _slot = measurement_slot(context, source_id, Measurement::Changes)?;
    let git = Git::for_checkout(context, path.to_owned(), &source)?;
    require_git_root(&git)?;
    let status = git_status(&git)?;
    let listing = checked_inventory(&git, FILE_INVENTORY)?;
    let paths = listing.split_terminator('\0').collect::<Vec<_>>();
    let fingerprint: Option<String> = if source.is_remote() {
        let client = git.source()?;
        observe_source(
            context,
            client,
            json!({"type":"workspaceChanges","path":path,"paths":paths}),
            || verify_target(db, input, &source).and_then(|()| client.verify_current(db)),
        )?
    } else {
        change_fingerprint(Path::new(path), &paths)?
    };
    let stable = status == git_status(&git)?;
    let checked_at = now(db)?;
    let has_changes = status
        .split_terminator('\0')
        .any(|line| !line.is_empty() && !line.starts_with("# "));
    let fingerprint = fingerprint.filter(|_| stable).map(|metadata| {
        let mut hash = Sha256::new();
        hash.update(status.as_bytes());
        hash.update(metadata.as_bytes());
        format!("{:x}", hash.finalize())
    });
    publish_change(
        db,
        input,
        &source,
        &checked_at,
        has_changes,
        fingerprint.as_deref(),
    )
}

/// Stores complete observations and preserves history when a checkout has moved.
fn publish_change(
    db: &mut Connection,
    input: &Value,
    source: &Source,
    time: &str,
    has_changes: bool,
    fingerprint: Option<&str>,
) -> io::Result<Value> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    verify_target(&tx, input, source)?;
    let id = required(input, "workspaceId")?;
    let project = required(input, "projectId")?;
    let path = required(input, "workspacePath")?;
    let previous = tx
        .query_row(
            "SELECT checked_at,last_changed_at,fingerprint,workspace_path
            FROM workspace_change_observations WHERE workspace_id=? AND project_id=? AND source_id=?",
            params![id, project, source.id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()
        .map_err(io::Error::other)?;
    let mut last_changed = previous.as_ref().and_then(|(_, date, _, _)| date.clone());
    let state = match fingerprint {
        Some(fingerprint) => {
            if let Some((checked, _, old, old_path)) = &previous {
                if checked.as_str() > time {
                    return Err(invalid("Workspace observation clock moved backwards."));
                }
                if old_path == path && old != fingerprint {
                    last_changed = Some(time.to_owned());
                }
            }
            tx.execute("INSERT INTO workspace_change_observations
                (workspace_id,project_id,source_id,workspace_path,fingerprint,checked_at,last_changed_at,has_changes)
                VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(workspace_id) DO UPDATE SET project_id=excluded.project_id,
                source_id=excluded.source_id,workspace_path=excluded.workspace_path,fingerprint=excluded.fingerprint,
                checked_at=excluded.checked_at,last_changed_at=excluded.last_changed_at,has_changes=excluded.has_changes",
                params![id, project, source.id, path, fingerprint, time, last_changed, has_changes])
                .map_err(io::Error::other)?;
            "checked"
        }
        None => {
            if previous.is_some_and(|(_, _, _, old_path)| old_path != path) {
                last_changed = None;
            }
            "partial"
        }
    };
    tx.commit().map_err(io::Error::other)?;
    Ok(json!({
        "projectId":project,"workspaceId":id,"sourceId":source.id,"workspacePath":path,
        "checkedAt":time,"lastChangedAt":last_changed,"hasChanges":has_changes,"state":state
    }))
}

/// Keeps source-native metadata on the verified transport and checks its response type.
fn observe_source<T: DeserializeOwned>(
    context: &Context,
    client: &Connected<'_>,
    request: Value,
    verify: impl Fn() -> io::Result<()>,
) -> io::Result<T> {
    let value = exchange_with_source(
        &context.source_file_helpers,
        client,
        request,
        Vec::new(),
        || verify().map_err(Failure::from),
    )
    .and_then(|result| result)
    .map_err(|error| io::Error::other(error.details))?;
    serde_json::from_value(value).map_err(io::Error::other)
}

/// Resolves the selected source and confirms the stored path before opening it.
fn target<'a>(
    context: &Context,
    db: &Connection,
    input: &'a Value,
    source_id: &str,
) -> io::Result<(Source, &'a str)> {
    let source = Source::select(&context.cache, Some(source_id), &context.settings)?;
    let path = required(input, "workspacePath")?;
    source.paths()?.validate(path)?;
    verify_target(db, input, &source)?;
    Ok((source, path))
}

/// Checks the workspace's actual source and exact requested path around a scan.
fn verify_target(db: &Connection, input: &Value, source: &Source) -> io::Result<()> {
    source.verify_current(db)?;
    if available(db, input)?["path"] != required(input, "workspacePath")? {
        return Err(invalid(
            "Workspace context changed. Refresh before checking it.",
        ));
    }
    Ok(())
}

/// Refuses an ancestor repository whose inventory would escape the selected checkout.
fn require_git_root(git: &Git<'_>) -> io::Result<()> {
    let exact = match git.paths() {
        SourcePaths::Host => {
            literal_directory(Path::new(&git.path))?;
            is_checkout_root(&git.path)?
        }
        SourcePaths::Posix | SourcePaths::Custom => {
            let result = git
                .capture(&["rev-parse", "--show-toplevel"], 16_384)?
                .require_complete()?
                .require_success()?;
            let root = result
                .stdout
                .strip_suffix('\n')
                .ok_or_else(|| invalid("Git directory reply is incomplete."))?;
            git.paths().same(root, &git.path)?
        }
    };
    if !exact {
        return Err(invalid(
            "Change checks require the exact root of a Git checkout.",
        ));
    }
    Ok(())
}

/// Reads Git status while ignoring counters that change when fetching a remote.
fn git_status(git: &Git<'_>) -> io::Result<String> {
    let status = checked_inventory(
        git,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
            "--no-ahead-behind",
        ],
    )?;
    Ok(status
        .split('\0')
        .filter(|line| !line.starts_with("# branch.upstream ") && !line.starts_with("# branch.ab "))
        .collect::<Vec<_>>()
        .join("\0"))
}

/// Accepts only complete inventories within the same cap as the desktop.
fn checked_inventory(git: &Git<'_>, args: &[&str]) -> io::Result<String> {
    let output = git
        .capture(args, INVENTORY_CAP)?
        .require_complete()?
        .require_success()?
        .stdout;
    if !output.is_empty() && !output.ends_with('\0') {
        return Err(invalid("Git change inventory is incomplete."));
    }
    Ok(output)
}

/// Uses the persisted profile's timestamp format for completed observations.
fn now(db: &Connection) -> io::Result<String> {
    db.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
        row.get(0)
    })
    .map_err(io::Error::other)
}
