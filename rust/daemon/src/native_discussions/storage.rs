use std::io;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::Value;
use uuid::Uuid;

use crate::application_wire::invalid;
use crate::native_profile::{path_name, string};
use crate::native_runtime::Connected;
use crate::native_workspace::Workspace;

const ENVIRONMENTS: &str = "SELECT id,source_id,path,discussion_key,discussion_thread_id,
    discussion_creation_cancelled FROM projects WHERE kind='discussion'";

pub(super) struct Environment {
    pub id: String,
    pub source: Option<String>,
    pub path: String,
    pub key: Option<String>,
    pub thread: Option<String>,
    pub cancelled: bool,
}

/// Loads the persisted identity and the independent markers for cancellation and confirmation.
pub(super) fn environment(db: &Connection, id: &str) -> io::Result<Environment> {
    db.query_row(&format!("{ENVIRONMENTS} AND id=?1"), [id], environment_row)
        .optional()
        .map_err(io::Error::other)?
        .ok_or_else(|| invalid("Discussion setup does not belong to the requested source."))
}

/// Reads the registered environment markers for the cache-only discussions list.
pub(super) fn environments(db: &Connection) -> io::Result<Vec<Environment>> {
    let mut statement = db.prepare(ENVIRONMENTS).map_err(io::Error::other)?;
    statement
        .query_map([], environment_row)
        .map_err(io::Error::other)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(io::Error::other)
}

/// Claims one draft and its primary workspace without changing any existing context ownership.
pub(super) fn allocate(
    db: &mut Connection,
    client: &Connected<'_>,
    path: &str,
    key: &str,
) -> io::Result<Environment> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    client.verify_current(&tx)?;
    let existing = tx
        .query_row(
            &format!("{ENVIRONMENTS} AND discussion_key=?1"),
            [key],
            environment_row,
        )
        .optional()
        .map_err(io::Error::other)?;
    if let Some(existing) = existing {
        if existing.source.as_deref() != Some(&client.source_id) || existing.path != path {
            return Err(invalid(
                "Discussion draft belongs to another source or working directory.",
            ));
        }
        if existing.cancelled {
            return Err(invalid(
                "This discussion setup has been cancelled. Start a new discussion instead.",
            ));
        }
        return Ok(existing);
    }
    let owner = tx
        .query_row(
            "SELECT id,kind FROM projects WHERE source_key=?1 AND path=?2",
            params![client.source_id, path],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    let id = if let Some((id, kind)) = owner {
        if kind != "discussion" {
            return Err(invalid(
                "A project already owns the requested discussion directory.",
            ));
        }
        let changed = tx
            .execute(
                "UPDATE projects SET discussion_key=?2 WHERE id=?1 AND discussion_key IS NULL
            AND source_id=?3 AND discussion_creation_cancelled=0",
                params![id, key, client.source_id],
            )
            .map_err(io::Error::other)?;
        if changed != 1 {
            return Err(invalid(
                "Discussion directory already belongs to another draft.",
            ));
        }
        id
    } else {
        let id = Uuid::new_v4().to_string();
        tx.execute("INSERT INTO projects(id,source_id,source_key,path,default_name,kind,discussion_key,
            created_at,updated_at,last_seen_at) VALUES(?1,?2,?2,?3,?4,'discussion',?5,
            strftime('%Y-%m-%dT%H:%M:%fZ','now'),strftime('%Y-%m-%dT%H:%M:%fZ','now'),strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
            params![id,client.source_id,path,path_name(path).unwrap_or(path),key]).map_err(io::Error::other)?;
        tx.execute(
            "INSERT INTO project_workspaces(id,project_id,source_id,source_key,path,is_primary)
            VALUES(?1,?2,?3,?3,?4,1)",
            params![Uuid::new_v4().to_string(), id, client.source_id, path],
        )
        .map_err(io::Error::other)?;
        id
    };
    let stored = environment(&tx, &id)?;
    tx.commit().map_err(io::Error::other)?;
    Ok(stored)
}

/// Finds the original physical identity without allocating a replacement workspace.
pub(super) fn primary(db: &Connection, environment: &Environment) -> io::Result<String> {
    db.query_row(
        "SELECT id FROM project_workspaces WHERE project_id=?1 AND source_id IS ?2
        AND path=?3 AND is_primary=1 AND removed_at IS NULL",
        params![environment.id, environment.source, environment.path],
        |row| row.get(0),
    )
    .optional()
    .map_err(io::Error::other)?
    .ok_or_else(|| invalid("Discussion execution context is unavailable."))
}

/// Pins a confirmed native identity even if the user later deletes its cached thread.
pub(crate) fn confirm(db: &Connection, workspace: &Workspace, thread: &Value) -> io::Result<()> {
    let thread =
        string(&thread["id"]).ok_or_else(|| invalid("Codex returned no discussion identity."))?;
    let changed = db.execute("UPDATE projects SET discussion_thread_id=?4
        WHERE id=?1 AND source_id=?2 AND kind='discussion' AND discussion_creation_cancelled=0
          AND (discussion_thread_id IS NULL OR discussion_thread_id=?4)
          AND EXISTS(SELECT 1 FROM threads WHERE id=?4 AND source_id=?2 AND project_id=?1
              AND current_workspace_id=?3 AND cwd=?5 AND parent_thread_id IS NULL AND sub_agent_source_json IS NULL)",
        params![workspace.project_id,workspace.source_id,workspace.id,thread,workspace.path]).map_err(io::Error::other)?;
    if changed != 1 {
        return Err(invalid(
            "Native discussion identity does not match its execution context.",
        ));
    }
    Ok(())
}

/// Abandons only unbound allocation, keeping the source directory and any native conversations.
pub(super) fn cancel(db: &mut Connection, id: &str, source: Option<&str>) -> io::Result<Value> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let stored = environment(&tx, id)?;
    if stored.source.as_deref() != source {
        return Err(invalid(
            "Discussion setup does not belong to the requested source.",
        ));
    }
    if stored.thread.is_some()
        || !crate::native_profile::discussion_threads(&tx, Some(id), None)?.is_empty()
    {
        return Err(invalid(
            "This discussion already has a native identity; use its conversation actions instead.",
        ));
    }
    let bound = tx.query_row("SELECT EXISTS(SELECT 1 FROM workspace_execution_reservations
          WHERE project_id=?1 AND (thread_id IS NOT NULL OR turn_id IS NOT NULL OR operation<>'turn'))", [id],
        |row| row.get::<_, bool>(0)).map_err(io::Error::other)?;
    if bound {
        return Err(invalid(
            "A bound execution must be reconciled before abandoning discussion setup.",
        ));
    }
    tx.execute(
        "DELETE FROM workspace_execution_reservations WHERE project_id=?1",
        [id],
    )
    .map_err(io::Error::other)?;
    tx.execute(
        "UPDATE projects SET discussion_creation_cancelled=1 WHERE id=?1",
        [id],
    )
    .map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)?;
    Ok(Value::Null)
}

/// Protects a draft's private directory from ordinary discovery, including abandoned drafts.
pub(crate) fn owns_path(db: &Connection, source: &str, path: &str) -> io::Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM projects WHERE source_key=?1 AND path=?2 AND kind='discussion')",
        params![source,path], |row| row.get(0)).map_err(io::Error::other)
}

/// Reads the registered setup state without conflating a lost reply with an empty discussion.
fn environment_row(row: &Row<'_>) -> rusqlite::Result<Environment> {
    Ok(Environment {
        id: row.get(0)?,
        source: row.get(1)?,
        path: row.get(2)?,
        key: row.get(3)?,
        thread: row.get(4)?,
        cancelled: row.get(5)?,
    })
}
