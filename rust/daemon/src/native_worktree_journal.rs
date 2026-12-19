use std::io;

use rusqlite::{Connection, TransactionBehavior, params};
use uuid::Uuid;

use super::{Movement, Target};
use crate::application_wire::invalid;
use crate::source_paths::SourcePaths;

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
    if busy(&tx, &t.source, None)? {
        return Err(invalid(
            "This source already has a reserved execution or workspace operation.",
        ));
    }
    let id = Uuid::new_v4().to_string();
    if let Some(m) = movement {
        require_free_path(&tx, &t.source, &t.workspace, &m.destination)?;
        tx.execute("INSERT INTO workspace_moves (id,workspace_id,project_id,source_id,primary_workspace_id,
            project_path,workspace_path,repository_path,destination_path,git_directory,root_path,expected_head,expected_branch,state)
            VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,'preparing')",
            params![id,t.workspace,t.project,t.source,t.primary,t.checkout,t.path,t.common,m.destination,m.git_dir,m.root,m.head,m.branch])
            .map_err(io::Error::other)?;
    } else {
        insert_removal(&tx, &id, t, force, false)?;
    }
    tx.commit().map_err(io::Error::other)?;
    Ok(id)
}

/// Checks all catalogue owners with the source's native path comparison.
pub(super) fn require_free_path(
    db: &Connection,
    source: &str,
    workspace: &str,
    destination: &str,
) -> io::Result<()> {
    let (kind, settings): (String, String) = db
        .query_row(
            "SELECT kind,settings FROM sources WHERE id=?",
            [source],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(io::Error::other)?;
    let space = SourcePaths::for_saved(&kind, &settings)?;
    let mut statement = db
        .prepare(
            "SELECT path FROM project_workspaces
        WHERE source_id=? AND id!=? AND removed_at IS NULL",
        )
        .map_err(io::Error::other)?;
    let paths = statement
        .query_map(params![source, workspace], |row| row.get::<_, String>(0))
        .map_err(io::Error::other)?;
    for path in paths {
        let path = path.map_err(io::Error::other)?;
        if space.contains(&path, destination)? && space.contains(destination, &path)? {
            return Err(invalid("Another workspace owns the destination."));
        }
    }
    Ok(())
}

/// Checks competing durable work while allowing an undispatched removal to wait.
pub(super) fn busy(db: &Connection, source: &str, except: Option<&str>) -> io::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM workspace_execution_reservations WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_transitions WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_creations WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_moves WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_removals WHERE source_id=?1 AND id IS NOT ?2
            AND (deferred_state IS NULL OR deferred_state='processing'))",
        params![source, except],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}

/// Uses the same removal journal for immediate and queued deletion.
pub(super) fn insert_removal(
    db: &Connection,
    id: &str,
    t: &Target,
    force: bool,
    queued: bool,
) -> io::Result<()> {
    db.execute(
        "INSERT INTO workspace_removals (id,workspace_id,project_id,source_id,primary_workspace_id,
        project_path,workspace_path,repository_path,force,state,deferred_state,requested_at)
        VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'preparing',CASE WHEN ?10 THEN 'queued' END,
            CASE WHEN ?10 THEN strftime('%Y-%m-%dT%H:%M:%fZ','now') END)",
        params![
            id,
            t.workspace,
            t.project,
            t.source,
            t.primary,
            t.checkout,
            t.path,
            t.common,
            force,
            queued
        ],
    )
    .map_err(io::Error::other)?;
    Ok(())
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
        relocate_path(&tx, &t.project, &t.workspace, &t.path, &m.destination)?;
    } else {
        tx.execute("UPDATE project_workspaces SET removed_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?",[&t.workspace])
            .map_err(io::Error::other)?;
    }
    tx.commit().map_err(io::Error::other)
}

/// Publishes a verified path and preserves its conversation associations inside the caller's transaction.
pub(super) fn relocate_path(
    db: &Connection,
    project: &str,
    workspace: &str,
    from: &str,
    to: &str,
) -> io::Result<()> {
    db.execute("INSERT INTO workspace_path_aliases (workspace_id,path,valid_from,valid_until)
        VALUES(?1,?2,COALESCE((SELECT MAX(valid_until) FROM workspace_path_aliases WHERE workspace_id=?1),
        (SELECT created_at FROM projects WHERE id=?3)),strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        params![workspace,from,project]).map_err(io::Error::other)?;
    let rows = db
        .execute(
            "UPDATE project_workspaces SET path=?1 WHERE id=?2 AND project_id=?3 AND path=?4",
            params![to, workspace, project, from],
        )
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid("Workspace path or identity changed."));
    }
    db.execute(
        "UPDATE projects SET path=?1,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?2
        AND EXISTS(SELECT 1 FROM project_workspaces WHERE id=?3 AND is_primary=1)",
        params![to, project, workspace],
    )
    .map_err(io::Error::other)?;
    // Codex can still be bound to the first path when moves happen back to back.
    db.execute("INSERT INTO workspace_thread_relocations(thread_id,workspace_id,previous_path)
        SELECT id,current_workspace_id,?1 FROM threads WHERE current_workspace_id=?2
        ON CONFLICT(thread_id) DO UPDATE SET workspace_id=excluded.workspace_id,previous_path=excluded.previous_path
            WHERE workspace_thread_relocations.workspace_id!=excluded.workspace_id",
        params![from,workspace]).map_err(io::Error::other)?;
    db.execute(
        "UPDATE threads SET cwd=? WHERE current_workspace_id=?",
        params![to, workspace],
    )
    .map_err(io::Error::other)?;
    Ok(())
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
