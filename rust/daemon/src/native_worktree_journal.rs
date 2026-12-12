use std::io;

use rusqlite::{Connection, TransactionBehavior, params};
use uuid::Uuid;

use super::{Movement, Target};
use crate::application_wire::invalid;

/// Validates the catalogue and inserts an intent on the same writer transaction.
pub(super) fn reserve(
    db: &mut Connection,
    t: &Target,
    movement: Option<&Movement>,
    force: bool,
) -> io::Result<String> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    validate(&tx, t, movement.is_none())?;
    let busy = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_execution_reservations WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_transitions WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_creations WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_moves WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_removals WHERE source_id=?1)",
            [&t.source],
            |row| row.get::<_, bool>(0),
        )
        .map_err(io::Error::other)?;
    if busy {
        return Err(invalid(
            "This source already has a reserved execution or workspace operation.",
        ));
    }
    let id = Uuid::new_v4().to_string();
    if let Some(m) = movement {
        let owned = tx.query_row("SELECT EXISTS(SELECT 1 FROM project_workspaces WHERE source_id=? AND path=? AND removed_at IS NULL)",
            params![t.source,m.destination], |row| row.get::<_,bool>(0)).map_err(io::Error::other)?;
        if owned {
            return Err(invalid("A workspace already owns the destination."));
        }
        tx.execute("INSERT INTO workspace_moves (id,workspace_id,project_id,source_id,primary_workspace_id,
            project_path,workspace_path,repository_path,destination_path,git_directory,root_path,expected_head,expected_branch,state)
            VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,'preparing')",
            params![id,t.workspace,t.project,t.source,t.primary,t.checkout,t.path,t.common,m.destination,m.git_dir,m.root,m.head,m.branch])
            .map_err(io::Error::other)?;
    } else {
        tx.execute("INSERT INTO workspace_removals (id,workspace_id,project_id,source_id,primary_workspace_id,
            project_path,workspace_path,repository_path,force,state) VALUES (?,?,?,?,?,?,?,?,?,'preparing')",
            params![id,t.workspace,t.project,t.source,t.primary,t.checkout,t.path,t.common,force]).map_err(io::Error::other)?;
    }
    tx.commit().map_err(io::Error::other)?;
    Ok(id)
}

/// Rechecks ownership against both frozen checkout identities.
pub(super) fn validate(db: &Connection, t: &Target, managed: bool) -> io::Result<()> {
    let valid = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM project_workspaces w JOIN project_workspaces p
        ON p.project_id=w.project_id AND p.source_id=w.source_id
        WHERE w.id=?1 AND w.project_id=?2 AND w.source_id=?3 AND w.path=?4 AND w.is_primary=0
        AND w.removed_at IS NULL AND (w.managed=1 OR ?5=0)
        AND p.id=?6 AND p.path=?7 AND p.is_primary=1 AND p.removed_at IS NULL)",
            params![
                t.workspace,
                t.project,
                t.source,
                t.path,
                managed,
                t.primary,
                t.checkout
            ],
            |row| row.get::<_, bool>(0),
        )
        .map_err(io::Error::other)?;
    if !valid {
        return Err(invalid("Workspace or primary identity changed."));
    }
    Ok(())
}

/// Publishes the catalogue and retains thread history in one transaction.
pub(super) fn publish(
    db: &mut Connection,
    id: &str,
    t: &Target,
    movement: Option<&Movement>,
) -> io::Result<()> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    validate(&tx, t, movement.is_none())?;
    let rows = tx
        .execute(
            &format!(
                "DELETE FROM {} WHERE id=? AND workspace_id=? AND state!='preparing'",
                journal(movement.is_some())
            ),
            params![id, t.workspace],
        )
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid("Workspace maintenance was already reconciled."));
    }
    if let Some(m) = movement {
        tx.execute("INSERT INTO workspace_path_aliases (workspace_id,path,valid_from,valid_until)
            VALUES(?1,?2,COALESCE((SELECT MAX(valid_until) FROM workspace_path_aliases WHERE workspace_id=?1),
            (SELECT created_at FROM projects WHERE id=?3)),strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
            params![t.workspace,t.path,t.project]).map_err(io::Error::other)?;
        tx.execute(
            "UPDATE project_workspaces SET path=? WHERE id=?",
            params![m.destination, t.workspace],
        )
        .map_err(io::Error::other)?;
        // Codex can still be bound to the first path when moves happen back to back.
        tx.execute("INSERT INTO workspace_thread_relocations(thread_id,workspace_id,previous_path)
            SELECT id,current_workspace_id,?1 FROM threads WHERE current_workspace_id=?2
            ON CONFLICT(thread_id) DO UPDATE SET workspace_id=excluded.workspace_id,previous_path=excluded.previous_path
                WHERE workspace_thread_relocations.workspace_id!=excluded.workspace_id",
            params![t.path,t.workspace]).map_err(io::Error::other)?;
        tx.execute(
            "UPDATE threads SET cwd=? WHERE current_workspace_id=?",
            params![m.destination, t.workspace],
        )
        .map_err(io::Error::other)?;
    } else {
        tx.execute("UPDATE project_workspaces SET removed_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?",[&t.workspace])
            .map_err(io::Error::other)?;
    }
    tx.commit().map_err(io::Error::other)
}

/// Releases an operation only in its caller's proven safe state.
pub(super) fn delete_intent(
    db: &Connection,
    id: &str,
    moving: bool,
    preparing: bool,
) -> io::Result<()> {
    let rows = db
        .execute(
            &format!(
                "DELETE FROM {} WHERE id=? AND (state='preparing')=?",
                journal(moving)
            ),
            params![id, preparing],
        )
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid(
            "Workspace maintenance changed while its outcome was being checked.",
        ));
    }
    Ok(())
}

/// Selects one of the two fixed journal names.
pub(super) fn journal(moving: bool) -> &'static str {
    if moving {
        "workspace_moves"
    } else {
        "workspace_removals"
    }
}
