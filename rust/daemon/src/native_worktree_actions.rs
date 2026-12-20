use std::io;
use std::path::Path;

use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};

use super::journal_entries::{busy, relocate_path, require_free_path};
use super::{changed, missing, primary, remote_source};
use crate::application_wire::invalid;
use crate::native_compose;
use crate::native_directory;
use crate::native_git_worktrees::{
    inventory, is_checkout_root, literal_directory, native_path, repository, same_path,
};
use crate::native_runtime::{Context, required};
use crate::native_workspace::snapshot;
use crate::native_worktree_activity::{require_idle, source_guard};
use crate::native_worktree_create_git::CreationGit;
use crate::native_worktrees::{find_primary, require_host_filesystem};

/// Holds the Git state the user reviewed before requesting a lock change.
struct LockEdit<'a> {
    locked: bool,
    expected: &'a Value,
    reason: &'a str,
}

/// Returns live lock metadata without interpreting a missing external checkout as unlocked.
pub(super) fn lock_state(context: &Context, db: &Connection, request: &Value) -> io::Result<Value> {
    let workspace = available(db, request)?;
    let source = required(request, "sourceId")?;
    if workspace["isPrimary"] == true {
        return Ok(lock_dto(&workspace, false, None));
    }
    let remote = remote_source(context, source)?;
    if !remote {
        require_host_filesystem(context, source)?;
    }
    let client = remote
        .then(|| context.connect(Some(source), false, false, false))
        .transpose()?;
    let git = CreationGit(client.as_ref());
    let checkout = lock_checkout(db, required(request, "projectId")?, source)?;
    let state = inspect_lock(&git, &workspace, &checkout)?;
    if let Some(client) = client {
        client.verify_current(db)?;
    }
    Ok(state)
}

/// Applies the reviewed Git lock while excluding other catalogue lifecycle writers.
pub(super) fn lock_update(
    context: &Context,
    db: &mut Connection,
    request: &Value,
) -> io::Result<Value> {
    let edit = lock_edit(request)?;
    let project = required(request, "projectId")?;
    let source = required(request, "sourceId")?;
    let (state, updated) = if remote_source(context, source)? {
        let _guard = source_guard(context, source, true)?;
        let client = context.connect(Some(source), false, false, false)?;
        apply_lock(db, &CreationGit(Some(&client)), request, &edit)?
    } else {
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        require_host_filesystem(context, source)?;
        let result = apply_lock(&tx, &CreationGit(None), request, &edit)?;
        tx.commit().map_err(io::Error::other)?;
        result
    };
    if updated {
        changed(context, project, source)?;
    }
    Ok(state)
}

/// Validates the requested lock state and its optional single-line reason.
fn lock_edit(request: &Value) -> io::Result<LockEdit<'_>> {
    let locked = request["locked"]
        .as_bool()
        .ok_or_else(|| invalid("Expected a Git lock state."))?;
    let expected = request
        .get("expectedReason")
        .filter(|value| value.is_null() || value.is_string())
        .ok_or_else(|| invalid("Review the current Git lock state before updating it."))?;
    let reason = match &request["reason"] {
        Value::Null => "",
        Value::String(reason)
            if reason.encode_utf16().count() <= 500 && !reason.contains(['\0', '\r', '\n']) =>
        {
            reason.trim()
        }
        _ => {
            return Err(invalid(
                "A Git lock reason must be a single line of at most 500 characters.",
            ));
        }
    };
    Ok(LockEdit {
        locked,
        expected,
        reason,
    })
}

/// Confirms the recorded checkout and Git state before and after the requested change.
fn apply_lock(
    db: &Connection,
    git: &CreationGit<'_, '_>,
    request: &Value,
    edit: &LockEdit<'_>,
) -> io::Result<(Value, bool)> {
    let project = required(request, "projectId")?;
    let source = required(request, "sourceId")?;
    let workspace = available(db, request)?;
    if workspace["path"] != request["workspacePath"] || workspace["isPrimary"] == true {
        return Err(invalid(
            "Only a reviewed secondary checkout can be locked or unlocked.",
        ));
    }
    let checkout = lock_checkout(db, project, source)?;
    let common = git.repository(&checkout)?;
    let before = inspect_lock(git, &workspace, &checkout)?;
    if before["supported"] != true || before["lockedReason"] != *edit.expected {
        return Err(invalid(
            "Git lock changed. Review the current state before retrying.",
        ));
    }
    require_unreserved(db, git, source, project, &common)?;
    if let Some(client) = git.0 {
        client.verify_current(db)?;
        if available(db, request)?["path"] != workspace["path"]
            || lock_checkout(db, project, source)? != checkout
        {
            return Err(invalid(
                "Workspace identity changed before updating the Git lock.",
            ));
        }
    }
    if edit.locked == before["lockedReason"].is_string() {
        return Ok((before, false));
    }
    let path = required(&workspace, "path")?;
    let args: &[&str] = match (edit.locked, edit.reason.is_empty()) {
        (false, _) => &["worktree", "unlock", "--", path],
        (true, true) => &["worktree", "lock", "--", path],
        (true, false) => &["worktree", "lock", "--reason", edit.reason, "--", path],
    };
    git.git(&checkout, args)?;
    let after = inspect_lock(git, &workspace, &checkout)?;
    if after["lockedReason"] != json!(edit.locked.then_some(edit.reason))
        || !git.same(&git.repository(&checkout)?, &common)
    {
        return Err(invalid("Git lock result could not be verified."));
    }
    if let Some(client) = git.0 {
        client.verify_current(db)?;
    }
    Ok((after, true))
}

/// Requires the catalogue's primary checkout to be available for Git lock operations.
fn lock_checkout(db: &Connection, project: &str, source: &str) -> io::Result<String> {
    let (primary, checkout) = find_primary(db, project, source)?;
    let workspace = snapshot(db, &primary)?;
    if workspace["movePending"] == true || workspace["removalPending"] == true {
        return Err(invalid(
            "The primary workspace is unavailable for reading Git locks.",
        ));
    }
    Ok(checkout)
}

/// Reads the exact registry entry while preserving empty and missing reasons.
fn inspect_lock(git: &CreationGit<'_, '_>, workspace: &Value, checkout: &str) -> io::Result<Value> {
    if let Some(client) = git.0 {
        crate::source_files::literal_directory(client, checkout)?;
    } else {
        literal_directory(Path::new(checkout))?;
    }
    let entries = git.inventory(checkout)?;
    if !entries
        .iter()
        .any(|entry| git.same(&entry.path, checkout) && !entry.bare)
    {
        return Err(invalid(
            "The project's principal checkout is not registered by Git.",
        ));
    }
    let path = required(workspace, "path")?;
    let (index, entry) = entries
        .iter()
        .enumerate()
        .find(|(_, entry)| git.same(&entry.path, path) && !entry.bare)
        .ok_or_else(|| {
            invalid("The workspace is not registered in the project's Git repository.")
        })?;
    Ok(lock_dto(
        workspace,
        index != 0,
        entry.locked_reason.as_deref(),
    ))
}

/// Returns the existing renderer lock DTO for either supported or unsupported checkouts.
fn lock_dto(workspace: &Value, supported: bool, reason: Option<&str>) -> Value {
    json!({"workspaceId":workspace["id"],"workspacePath":workspace["path"],"sourceId":workspace["sourceId"],
        "supported":supported,"lockedReason": reason})
}

/// Rejects unfinished journal operations on this project or another checkout sharing Git.
fn require_unreserved(
    db: &Connection,
    git: &CreationGit<'_, '_>,
    source: &str,
    project: &str,
    common: &str,
) -> io::Result<()> {
    let mut statement = db
        .prepare(
            "SELECT project_id,repository_path FROM workspace_moves WHERE source_id=?1
        UNION ALL SELECT project_id,repository_path FROM workspace_removals WHERE source_id=?1
        UNION ALL SELECT project_id,repository_path FROM workspace_creations WHERE source_id=?1",
        )
        .map_err(io::Error::other)?;
    for row in statement
        .query_map([source], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(io::Error::other)?
    {
        let (owner, repository) = row.map_err(io::Error::other)?;
        if owner == project || git.same(&repository, common) {
            return Err(invalid(
                "Reconcile pending workspace operations before changing Git locks.",
            ));
        }
    }
    Ok(())
}

/// Reattaches a verified existing directory and leaves filesystem movement to its owner.
pub(super) fn relocate(
    context: &Context,
    db: &mut Connection,
    request: &Value,
) -> io::Result<Value> {
    if request["confirmIdentity"] != true {
        return Err(invalid(
            "Confirm the identity of the manually moved directory.",
        ));
    }
    let project = required(request, "projectId")?;
    let source = required(request, "sourceId")?;
    let _guard = source_guard(context, source, true)?;
    require_host_filesystem(context, source)?;
    let workspace = available(db, request)?;
    let id = required(&workspace, "id")?;
    let from = required(&workspace, "path")?;
    let destination = Path::new(required(request, "destinationPath")?);
    literal_directory(destination)?;
    let to = native_path(destination)?;
    if same_path(from, &to) {
        return Ok(workspace);
    }
    if !missing(from)? {
        return Err(invalid("The previous workspace directory still exists."));
    }
    let client = context.connect(Some(source), false, false, false)?;
    require_idle(&client, &[from, &to])?;
    let compose = Some((project, id, workspace["composeUsed"] == true));
    native_compose::require_idle(&client, &to, Some(from), compose)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    if available(&tx, request)?["path"] != from || busy(&tx, source, None)? || !missing(from)? {
        return Err(invalid(
            "The workspace path changed or became active before reattachment.",
        ));
    }
    verify_relocation(context, &tx, &workspace, &to)?;
    publish_relocation(context, tx, &workspace, &to)
}

/// Publishes a reattachment with the thread aliases in the same catalogue transaction.
pub(super) fn publish_relocation(
    context: &Context,
    tx: Transaction<'_>,
    workspace: &Value,
    to: &str,
) -> io::Result<Value> {
    let id = required(workspace, "id")?;
    let project = required(workspace, "projectId")?;
    let source = required(workspace, "sourceId")?;
    let from = required(workspace, "path")?;
    require_free_path(&tx, source, id, to)?;
    relocate_path(&tx, project, id, from, to)?;
    let result = snapshot(&tx, id)?;
    tx.commit().map_err(io::Error::other)?;
    changed(context, project, source)?;
    if workspace["isPrimary"] == true {
        context.emit(json!({"type":"projects.updated","projects":crate::application_catalog::projects(&context.cache)?}))?;
    }
    Ok(result)
}

/// Requires linked checkouts to belong to the owning repository and to be registered at the new path.
fn verify_relocation(
    context: &Context,
    db: &Connection,
    workspace: &Value,
    destination: &str,
) -> io::Result<()> {
    let primary_workspace = workspace["isPrimary"] == true;
    let root = native_directory::inspect(Path::new(destination))?;
    if root.marker == native_directory::Marker::Missing && primary_workspace && !root.looks_bare {
        return Ok(());
    }
    if root.marker == native_directory::Marker::Missing
        || !is_checkout_root(destination)?
        || !inventory(destination)?
            .iter()
            .any(|entry| !entry.unavailable && same_path(&entry.path, destination))
    {
        return Err(invalid(
            "Repair the Git worktree links before reattaching it.",
        ));
    }
    if !primary_workspace {
        let (_, checkout) = primary(
            context,
            db,
            required(workspace, "projectId")?,
            required(workspace, "sourceId")?,
        )?;
        if !same_path(&repository(destination)?, &repository(&checkout)?) {
            return Err(invalid(
                "The reattached checkout does not belong to the project's repository.",
            ));
        }
    }
    Ok(())
}

/// Resolves a still-available workspace using explicit project and source ownership.
pub(super) fn available(db: &Connection, request: &Value) -> io::Result<Value> {
    let workspace = snapshot(db, required(request, "workspaceId")?)?;
    if workspace["projectId"] != required(request, "projectId")?
        || workspace["sourceId"] != required(request, "sourceId")?
        || !workspace["removedAt"].is_null()
        || workspace["movePending"] == true
        || workspace["removalPending"] == true
    {
        return Err(invalid(
            "The workspace is no longer available for the requested project and source.",
        ));
    }
    Ok(workspace)
}

/// Renames user-facing secondary metadata independently of Git or Codex availability.
pub(super) fn rename(db: &Connection, request: &Value) -> io::Result<Value> {
    let name = required(request, "name")?;
    if name.trim().encode_utf16().count() > 100
        || name.chars().any(|c| c <= '\u{001f}' || c == '\u{007f}')
    {
        return Err(invalid(
            "Workspace name must contain 1 to 100 characters without control characters.",
        ));
    }
    let rows = db
        .execute(
            "UPDATE project_workspaces SET name=? WHERE project_id=? AND id=?
        AND is_primary=0 AND removed_at IS NULL",
            params![
                name.trim(),
                required(request, "projectId")?,
                required(request, "workspaceId")?
            ],
        )
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid(
            "Only an available secondary workspace can be renamed.",
        ));
    }
    Ok(Value::Null)
}

/// Updates the reviewed work status and keeps the original completion timestamp on retry.
pub(super) fn work_status(db: &mut Connection, input: &Value) -> io::Result<Value> {
    let status = required(input, "workStatus")?;
    let expected = required(input, "expectedWorkStatus")?;
    if [status, expected]
        .into_iter()
        .any(|status| !matches!(status, "active" | "completed"))
    {
        return Err(invalid("Unsupported workspace work status."));
    }
    let id = required(input, "workspaceId")?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let workspace = snapshot(&tx, id)?;
    if workspace["projectId"] != input["projectId"]
        || workspace["sourceId"] != input["sourceId"]
        || workspace["path"] != input["workspacePath"]
        || !workspace["removedAt"].is_null()
        || workspace["isPrimary"] == true
        || workspace["movePending"] == true
        || workspace["removalPending"] == true
    {
        return Err(invalid(
            "Refresh the available secondary workspace before changing its work status.",
        ));
    }
    if workspace["workStatus"] == status {
        return Ok(workspace);
    }
    if workspace["workStatus"] != expected
        || input.get("expectedCompletedAt") != workspace.get("completedAt")
    {
        return Err(invalid(
            "The workspace work status changed. Refresh it before trying again.",
        ));
    }
    tx.execute("UPDATE project_workspaces SET work_status=?1,
        completed_at=CASE WHEN ?1='completed' THEN strftime('%Y-%m-%dT%H:%M:%fZ','now') END WHERE id=?2",
        params![status,id]).map_err(io::Error::other)?;
    let result = snapshot(&tx, id)?;
    tx.commit().map_err(io::Error::other)?;
    Ok(result)
}

/// Attributes historical turns to their execution worktree while counting active work at its current location.
pub(super) fn activity(db: &Connection, project: &str) -> io::Result<Value> {
    let mut statement = db.prepare("WITH owned AS (
        SELECT id, project_id, source_id, path, removed_at FROM project_workspaces WHERE project_id=?1
      ), conversations AS (
        SELECT t.id, t.current_workspace_id AS workspace_id, t.updated_at, t.status
        FROM threads t JOIN owned w ON w.id=t.current_workspace_id
        WHERE t.project_id=w.project_id AND t.source_id IS w.source_id
      ), events AS (
        SELECT workspace_id,updated_at AS happened_at FROM conversations
        UNION ALL SELECT c.workspace_id,t.started_at FROM turn_workspace_contexts c
            JOIN owned w ON w.id=c.workspace_id AND w.project_id=c.project_id
            JOIN turns t ON t.thread_id=c.thread_id AND t.id=c.turn_id
        UNION ALL SELECT c.workspace_id,t.completed_at FROM turn_workspace_contexts c
            JOIN owned w ON w.id=c.workspace_id AND w.project_id=c.project_id
            JOIN turns t ON t.thread_id=c.thread_id AND t.id=c.turn_id
      ), latest AS (
        SELECT workspace_id,MAX(julianday(happened_at)) AS happened_at FROM events GROUP BY workspace_id
      ), counts AS (
        SELECT workspace_id,COUNT(*) AS total,
        SUM(status IN ('active','running','inProgress','in_progress')) AS running FROM conversations GROUP BY workspace_id
      )
      SELECT json_object('workspaceId',w.id,'sourceId',w.source_id,'workspacePath',w.path,
        'lastActivityAt',strftime('%Y-%m-%dT%H:%M:%fZ',latest.happened_at),
        'conversationCount',COALESCE(counts.total,0),'activeConversationCount',COALESCE(counts.running,0),
        'pendingOperationCount',(SELECT COUNT(*) FROM workspace_execution_reservations r WHERE r.workspace_id=w.id)
            + (SELECT COUNT(*) FROM workspace_transitions x WHERE w.id IN (x.from_workspace_id,x.to_workspace_id))),
        CASE WHEN o.workspace_id IS NOT NULL THEN json_object('projectId',o.project_id,'workspaceId',o.workspace_id,
            'sourceId',o.source_id,'workspacePath',o.workspace_path,'checkedAt',o.checked_at,'lastChangedAt',o.last_changed_at,
            'hasChanges',json(CASE WHEN o.has_changes=1 THEN 'true' ELSE 'false' END),'state','cached') END
      FROM owned w LEFT JOIN latest ON latest.workspace_id=w.id LEFT JOIN counts ON counts.workspace_id=w.id
      LEFT JOIN workspace_change_observations o ON o.workspace_id=w.id AND o.project_id=w.project_id
        AND o.source_id=w.source_id AND o.workspace_path=w.path AND w.removed_at IS NULL ORDER BY w.id")
        .map_err(io::Error::other)?;
    let rows = statement
        .query_map([project], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(io::Error::other)?;
    let activities = rows
        .map(|row| {
            let (activity, changes) = row.map_err(io::Error::other)?;
            let mut activity: Value = serde_json::from_str(&activity).map_err(io::Error::other)?;
            if let Some(changes) = changes {
                activity["changes"] = serde_json::from_str(&changes).map_err(io::Error::other)?;
            }
            Ok(activity)
        })
        .collect::<io::Result<Vec<_>>>()?;
    Ok(Value::Array(activities))
}
