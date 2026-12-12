use std::io;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use super::journal_entries::{busy, insert_removal, validate};
use super::{
    Target, changed, dispatch, inspect_files, preflight, removal_force, require_trust, target,
};
use crate::application_wire::invalid;
use crate::native_profile::write_connection;
use crate::native_runtime::{Context, required};
use crate::native_worktree_activity::source_guard;
use crate::native_worktrees::require_local;

struct Intent {
    id: String,
    target: Target,
    force: bool,
}

/// Freezes a reviewed removal request without contacting or starting Codex.
pub(super) fn schedule(
    context: &Context,
    db: &mut Connection,
    request: &Value,
) -> io::Result<Value> {
    let target = target(context, db, request, true)?;
    let force = removal_force(request, &target)?;
    if !inspect_files(&target)?.is_empty() && !force {
        return Err(invalid(
            "Save or remove modified, untracked and ignored files before scheduling deletion.",
        ));
    }
    let transaction = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    validate(&transaction, &target, true)?;
    let reserved: bool = transaction.query_row("SELECT EXISTS(SELECT 1 FROM workspace_execution_reservations
        WHERE workspace_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_transitions WHERE ?1 IN (from_workspace_id,to_workspace_id))",
        [&target.workspace], |row| row.get(0)).map_err(io::Error::other)?;
    if reserved {
        return Err(invalid(
            "The workspace has an active or unresolved conversation operation.",
        ));
    }
    insert_removal(
        &transaction,
        &Uuid::new_v4().to_string(),
        &target,
        force,
        true,
    )?;
    transaction.commit().map_err(io::Error::other)?;
    changed(context, &target.project, &target.source)?;
    Ok(Value::Null)
}

/// Changes only still-undispatched intent owned by the given project and source.
pub(super) fn update(
    context: &Context,
    db: &Connection,
    request: &Value,
    retry: bool,
) -> io::Result<Value> {
    let id = required(request, "removalId")?;
    let project = required(request, "projectId")?;
    let source = required(request, "sourceId")?;
    let force = retry && request["force"] == true;
    if force {
        let intent = read(db, id)?.ok_or_else(|| invalid("Workspace removal does not exist."))?;
        if intent.target.project != project || intent.target.source != source {
            return Err(invalid("Removal ownership changed."));
        }
        require_local(context, source)?;
        validate(db, &intent.target, true)?;
        inspect_files(&intent.target)?;
    }
    let condition = "WHERE id=?1 AND project_id=?2 AND source_id=?3
        AND state='preparing' AND deferred_state IN ('queued','blocked')";
    let rows = if retry {
        db.execute(
            &format!(
                "UPDATE workspace_removals SET deferred_state='queued', blocked_reason=NULL,
            force=CASE WHEN ?4 THEN 1 ELSE force END {condition}"
            ),
            params![id, project, source, force],
        )
    } else {
        db.execute(
            &format!("DELETE FROM workspace_removals {condition}"),
            params![id, project, source],
        )
    }
    .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid(
            "Only a waiting or blocked removal of this project can be changed.",
        ));
    }
    changed(context, project, source)?;
    Ok(Value::Null)
}

/// Processes queued rows independently, leaving stopped sources and busy checkouts queued.
pub(super) fn poll(context: &Context) -> io::Result<()> {
    let mut db = write_connection(&context.cache)?;
    let queued = {
        let mut statement = db
            .prepare(
                "SELECT id FROM workspace_removals
            WHERE deferred_state='queued' AND state='preparing' ORDER BY requested_at,id",
            )
            .map_err(io::Error::other)?;
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(io::Error::other)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(io::Error::other)?
    };
    for id in queued {
        let Some(intent) = read(&db, &id)? else {
            continue;
        };
        if let Err(error) = process(context, &mut db, &intent) {
            context.emit(json!({"type":"error","requestType":"projectWorkspaces.remove","message":error.to_string()}))?;
        }
    }
    Ok(())
}

/// Claims once across desktop instances, and returns to the queue only before dispatch.
fn process(context: &Context, db: &mut Connection, intent: &Intent) -> io::Result<()> {
    let target = &intent.target;
    if require_local(context, &target.source).is_err() {
        return Ok(());
    }
    let Some(client) = context.ready(&target.source)? else {
        return Ok(());
    };
    let _guard = match source_guard(context, &target.source, true) {
        Ok(guard) => guard,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
        Err(error) => return Err(error),
    };
    if !claim(db, intent)? {
        return Ok(());
    }
    let _ = changed(context, &target.project, &target.source);
    let result = require_trust(&client, &target.checkout)
        .and_then(|()| preflight(&client, db, target, None, intent.force));
    if let Err(error) = result {
        let reason = (error.kind() != io::ErrorKind::WouldBlock).then(|| error.to_string());
        db.execute("UPDATE workspace_removals SET deferred_state=CASE WHEN ?2 IS NULL THEN 'queued' ELSE 'blocked' END,
            blocked_reason=?2 WHERE id=?1 AND state='preparing' AND deferred_state='processing'",
            params![intent.id,reason]).map_err(io::Error::other)?;
        changed(context, &target.project, &target.source)?;
        return Ok(());
    }
    let outcome = dispatch(db, &intent.id, target, None, intent.force, true);
    changed(context, &target.project, &target.source)?;
    outcome
}

/// Acquires exclusion on the same writer transaction that checks for competing work.
fn claim(db: &mut Connection, intent: &Intent) -> io::Result<bool> {
    let transaction = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    if busy(&transaction, &intent.target.source, Some(&intent.id))? {
        return Ok(false);
    }
    let rows = transaction
        .execute(
            "UPDATE workspace_removals SET deferred_state='processing'
        WHERE id=?1 AND state='preparing' AND deferred_state='queued' AND force=?2",
            params![intent.id, intent.force],
        )
        .map_err(io::Error::other)?;
    transaction.commit().map_err(io::Error::other)?;
    Ok(rows == 1)
}

/// Reads saved identity and consent without accepting a new path from the renderer.
fn read(db: &Connection, id: &str) -> io::Result<Option<Intent>> {
    db.query_row(
        "SELECT workspace_id,project_id,source_id,workspace_path,primary_workspace_id,
        project_path,repository_path,force FROM workspace_removals WHERE id=?",
        [id],
        |row| {
            Ok(Intent {
                id: id.into(),
                target: Target {
                    workspace: row.get(0)?,
                    project: row.get(1)?,
                    source: row.get(2)?,
                    path: row.get(3)?,
                    primary: row.get(4)?,
                    checkout: row.get(5)?,
                    common: row.get(6)?,
                },
                force: row.get(7)?,
            })
        },
    )
    .optional()
    .map_err(io::Error::other)
}
