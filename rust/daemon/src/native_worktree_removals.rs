use std::io;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use super::journal_entries::{busy, insert_removal, validate};
use super::{
    Target, changed, dispatch, inspect_files, preflight, removal_force, require_trust, target,
};
use super::{remote_move, remote_remove, remote_source};
use crate::application_wire::invalid;
use crate::native_profile::write_connection;
use crate::native_runtime::{Context, required};
use crate::native_worktree_activity::source_guard;
use crate::native_worktree_create_git::CreationGit;
use crate::native_worktrees::require_host_filesystem;
use crate::source_paths::SourcePaths;

struct Intent {
    id: String,
    target: Target,
    force: bool,
}

/// Freezes a reviewed removal request before it can enter the deferred queue.
pub(super) fn schedule(
    context: &Context,
    db: &mut Connection,
    request: &Value,
) -> io::Result<Value> {
    let remote = if remote_source(context, required(request, "sourceId")?)? {
        Some(context.connect(Some(required(request, "sourceId")?), false, false, false)?)
    } else {
        None
    };
    let target = match &remote {
        Some(client) => remote_move::target(db, request, &CreationGit(Some(client)), true)?,
        None => target(context, db, request, true)?,
    };
    let force = removal_force(request, &target)?;
    let files = match &remote {
        Some(client) => remote_remove::inspect_files(client, &target)?,
        None => inspect_files(&target)?,
    };
    if !files.is_empty() && !force {
        return Err(invalid(
            "Save or remove modified, untracked and ignored files before scheduling deletion.",
        ));
    }
    let transaction = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    if let Some(client) = &remote {
        client.verify_current(&transaction)?;
    }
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
        validate(db, &intent.target, true)?;
        if remote_source(context, source)? {
            let client = context.connect(Some(source), false, false, false)?;
            remote_remove::inspect_files(&client, &intent.target)?;
        } else {
            require_host_filesystem(context, source)?;
            inspect_files(&intent.target)?;
        }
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
    let Ok(owner) = crate::application_catalog::Source::select(
        &context.cache,
        Some(&target.source),
        &context.settings,
    ) else {
        return Ok(());
    };
    if !owner.has_local_access() && !owner.is_remote() {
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
    let result = if client.paths != SourcePaths::Host {
        remote_remove::preflight(&client, db, target, &intent.id, intent.force).map(Some)
    } else {
        require_trust(&client, &target.checkout)
            .and_then(|()| preflight(&client, db, target, None, intent.force))
            .map(|()| None)
    };
    let proof = match result {
        Ok(proof) => proof,
        Err(error) => {
            let reason = (error.kind() != io::ErrorKind::WouldBlock).then(|| error.to_string());
            db.execute("UPDATE workspace_removals SET deferred_state=CASE WHEN ?2 IS NULL THEN 'queued' ELSE 'blocked' END,
            blocked_reason=?2 WHERE id=?1 AND state='preparing' AND deferred_state='processing'",
            params![intent.id,reason]).map_err(io::Error::other)?;
            changed(context, &target.project, &target.source)?;
            return Ok(());
        }
    };
    let outcome = match proof {
        Some(proof) => {
            remote_remove::dispatch(&client, db, &intent.id, target, &proof, intent.force, true)
        }
        None => dispatch(db, &intent.id, target, None, intent.force, true),
    };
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
