use std::io;

use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_chat::{native_status, read_thread};
use crate::native_chat_mapping as mapping;
use crate::native_profile::{string, write_thread};
use crate::native_runtime::{Connected, Context};
use crate::native_workspace::{self, Workspace};
use crate::native_worktree_activity::{discussion_guard, source_guard};

use super::storage;

const UNRESOLVED: &str =
    "Discussion creation is unresolved; reconcile its execution before retrying.";

pub(super) struct Pending {
    pub id: String,
    pub preparing: bool,
}

/// Reads only a single unbound allocation belonging to the exact source and workspace.
pub(super) fn pending(db: &Connection, workspace: &Workspace) -> io::Result<Option<Pending>> {
    let mut query = db
        .prepare(
            "SELECT id,state,workspace_id=?2 AND source_id=?3 AND cwd=?4
          AND thread_id IS NULL AND turn_id IS NULL AND operation='turn'
        FROM workspace_execution_reservations WHERE project_id=?1 LIMIT 2",
        )
        .map_err(io::Error::other)?;
    let rows = query
        .query_map(
            params![
                workspace.project_id,
                workspace.id,
                workspace.source_id,
                workspace.path
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .map_err(io::Error::other)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(io::Error::other)?;
    match rows.as_slice() {
        [] => Ok(None),
        [(id, state, true)]
            if matches!(state.as_str(), "preparing" | "submitting" | "uncertain") =>
        {
            Ok(Some(Pending {
                id: id.clone(),
                preparing: state == "preparing",
            }))
        }
        _ => Err(invalid(UNRESOLVED)),
    }
}

/// Releases an exact journal entry only in the phase already verified by the caller.
pub(super) fn release(db: &Connection, workspace: &Workspace, pending: &Pending) -> io::Result<()> {
    let changed = db
        .execute(
            "DELETE FROM workspace_execution_reservations
        WHERE id=?1 AND project_id=?2 AND source_id=?3 AND cwd=?4 AND workspace_id=?5
          AND thread_id IS NULL AND turn_id IS NULL AND operation='turn'
          AND ((?6 AND state='preparing') OR (NOT ?6 AND state IN ('submitting','uncertain')))",
            params![
                pending.id,
                workspace.project_id,
                workspace.source_id,
                workspace.path,
                workspace.id,
                pending.preparing
            ],
        )
        .map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid(UNRESOLVED));
    }
    Ok(())
}

/// Accepts only positive Codex evidence for the original draft and commits it atomically.
pub(super) fn recover(
    db: &mut Connection,
    client: &Connected<'_>,
    workspace: &Workspace,
    key: &str,
    pending: &Pending,
) -> io::Result<Value> {
    let response = client.call(
        "opencodex/threads/list",
        json!({"workingDirectories":[workspace.path],"pageSize":2,
        "archived":false,"sourceKinds":["cli","vscode","exec","appServer","unknown"]}),
    )?;
    let Some([candidate]) = response["threads"].as_array().map(Vec::as_slice) else {
        return Err(invalid(UNRESOLVED));
    };
    if !response["nextCursor"].is_null()
        || candidate["projectPath"] != workspace.path
        || !candidate["parentThreadId"].is_null()
        || !candidate["subAgentSource"].is_null()
    {
        return Err(invalid(UNRESOLVED));
    }
    let id = string(&candidate["id"]).ok_or_else(|| invalid(UNRESOLVED))?;
    let response = read_thread(client, id)?;
    let metadata = &response["thread"];
    if metadata["id"] != id
        || metadata["cwd"] != workspace.path
        || !matches!(native_status(metadata), "idle" | "notLoaded")
    {
        return Err(invalid(UNRESOLVED));
    }
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    client.verify_current(&tx)?;
    let current = native_workspace::discussion_workspace(
        &tx,
        &workspace.source_id,
        &workspace.path,
        &workspace.id,
        key,
    )?;
    let mut thread = mapping::thread(
        &tx,
        metadata,
        &workspace.source_id,
        &Value::Null,
        &Value::Null,
        false,
        false,
    );
    release(&tx, &current, pending)?;
    if let Some(stored) = crate::native_profile::thread(&tx, id)? {
        if stored["isArchived"] == true {
            return Err(invalid(UNRESOLVED));
        }
        crate::native_chat::merge_display(&mut thread, &stored);
    }
    write_thread(&tx, &current, &thread)?;
    storage::confirm(&tx, &current, &thread)?;
    tx.commit().map_err(io::Error::other)?;
    thread["discussionEnvironmentId"] = json!(workspace.project_id);
    Ok(thread)
}

/// Applies the same recovery when an explicit workspace reconciler reaches a personal draft.
pub(crate) fn reconcile(
    context: &Context,
    db: &mut Connection,
    project: &str,
    reservation: &str,
) -> io::Result<bool> {
    let Some(snapshot) =
        crate::application_catalog::project_by_id(db, project).map_err(io::Error::other)?
    else {
        return Ok(false);
    };
    if snapshot["kind"] != "discussion" {
        return Ok(false);
    }
    let environment = storage::environment(db, project)?;
    let key = environment
        .key
        .as_deref()
        .ok_or_else(|| invalid(UNRESOLVED))?;
    let source = environment
        .source
        .as_deref()
        .ok_or_else(|| invalid(UNRESOLVED))?;
    let _draft_guard = discussion_guard(context, key, false)?;
    let _source_guard = source_guard(context, source, false)?;
    let primary = storage::primary(db, &environment)?;
    let workspace =
        native_workspace::discussion_workspace(db, source, &environment.path, &primary, key)?;
    let pending = pending(db, &workspace)?
        .filter(|pending| pending.id == reservation)
        .ok_or_else(|| invalid(UNRESOLVED))?;
    if pending.preparing {
        release(db, &workspace, &pending)?;
    } else {
        let client = context.connect(Some(source), false, false, false)?;
        recover(db, &client, &workspace, key, &pending)?;
    }
    crate::native_worktrees::changed(context, project, source)?;
    Ok(true)
}
