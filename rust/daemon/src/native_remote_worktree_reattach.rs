use std::io;

use rusqlite::{Connection, TransactionBehavior};
use serde_json::Value;

use super::actions::{available, publish_relocation};
use super::journal_entries::busy;
use crate::application_wire::invalid;
use crate::native_compose;
use crate::native_runtime::{Context, required};
use crate::native_worktree_activity::{require_idle, source_guard};
use crate::native_worktree_create_git::CreationGit;
use crate::native_worktrees::find_primary;
use crate::source_files;
use crate::source_paths::{join_posix, normalize_posix};

/// Reattaches a source-owned directory that the user moved and repaired outside OpenCodexUI.
pub(super) fn run(context: &Context, db: &mut Connection, request: &Value) -> io::Result<Value> {
    if request["confirmIdentity"] != true {
        return Err(invalid(
            "Confirm the identity of the manually moved directory.",
        ));
    }
    let project = required(request, "projectId")?;
    let source = required(request, "sourceId")?;
    let _guard = source_guard(context, source, true)?;
    let workspace = available(db, request)?;
    let id = required(&workspace, "id")?;
    let from = required(&workspace, "path")?;
    let old = normalize_posix(from)?;
    let to = normalize_posix(required(request, "destinationPath")?)?;
    let primary = find_primary(db, project, source)?;
    let client = context.connect(Some(source), false, false, false)?;
    let git = CreationGit(Some(&client));
    source_files::literal_directory(&client, &to)?;
    if old == to {
        client.verify_current(db)?;
        return available(db, request);
    }
    if !git.remote_missing(&old)? {
        return Err(invalid("The previous workspace directory still exists."));
    }
    let compose = Some((project, id, workspace["composeUsed"] == true));
    let paths = [old.as_str(), to.as_str()];
    native_compose::require_idle(&client, &to, Some(&old), compose)?;
    require_idle(&client, &paths)?;
    verify_checkout(&git, &to, (id != primary.0).then_some(primary.1.as_str()))?;
    native_compose::require_idle(&client, &to, Some(&old), compose)?;
    require_idle(&client, &paths)?;
    if !git.remote_missing(&old)? {
        return Err(invalid(
            "The previous workspace path returned during reattachment.",
        ));
    }

    let transaction = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    client.verify_current(&transaction)?;
    if available(&transaction, request)? != workspace
        || find_primary(&transaction, project, source)? != primary
        || busy(&transaction, source, None)?
    {
        return Err(invalid(
            "The workspace changed or became active before reattachment.",
        ));
    }
    publish_relocation(context, transaction, &workspace, &to)
}

/// Requires the repaired Git link to be registered in the same repository for a secondary.
fn verify_checkout(git: &CreationGit<'_, '_>, path: &str, primary: Option<&str>) -> io::Result<()> {
    let client = git.0.ok_or_else(|| invalid("Expected a remote source."))?;
    let entries = source_files::posix_directory_names(client, path)?;
    if !entries.iter().any(|entry| entry == ".git") {
        let looks_bare = ["HEAD", "objects"]
            .iter()
            .all(|name| entries.iter().any(|entry| entry == name));
        if primary.is_none() && !looks_bare {
            return Ok(());
        }
        return Err(invalid(
            "Repair the Git worktree links before reattaching it.",
        ));
    }
    let marker = source_files::metadata(client, &join_posix(path, ".git"))?;
    if marker["isDirectory"] == true {
        source_files::require_literal_metadata(&marker, "isDirectory")?;
    } else {
        source_files::require_literal_metadata(&marker, "isFile")?;
    }
    let top = git.git(path, &["rev-parse", "--show-toplevel"])?;
    if normalize_posix(top.trim_end_matches('\n'))? != path
        || !git
            .inventory(path)?
            .iter()
            .any(|entry| entry.path == path && !entry.unavailable)
    {
        return Err(invalid(
            "Repair the Git worktree links before reattaching it.",
        ));
    }
    let common = git.repository(path)?;
    if let Some(primary) = primary
        && !git.same(&git.repository(primary)?, &common)
    {
        return Err(invalid(
            "The reattached checkout does not belong to the project's repository.",
        ));
    }
    Ok(())
}
