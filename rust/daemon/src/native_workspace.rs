use std::io;

use crate::source_paths::SourcePaths;
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_wire::invalid;

const WORKSPACE_COLUMNS: &str = "w.id, w.project_id, w.source_id, w.path, w.name, w.is_primary,
    w.managed, w.removed_at, w.compose_used, w.work_status, w.completed_at,
    EXISTS(SELECT 1 FROM workspace_removals WHERE workspace_id = w.id),
    EXISTS(SELECT 1 FROM workspace_moves WHERE workspace_id = w.id
      OR (primary_snapshot IS NOT NULL AND project_id = w.project_id))";

/// A durable execution context owned by an explicit project and source.
pub(crate) struct Workspace {
    pub id: String,
    pub project_id: String,
    pub source_id: String,
    pub path: String,
    pub discussion: bool,
    pub primary_path: Option<String>,
    pub path_aliases: Vec<String>,
    pub previous_thread_path: Option<String>,
    pub context: Value,
}

/// Uses the workspace catalogue even if Codex is stopped or the project is orphaned.
pub(crate) fn list(database: &Connection, project_id: &str) -> rusqlite::Result<Value> {
    let mut statement = database.prepare(&format!(
        "SELECT {WORKSPACE_COLUMNS}
        FROM project_workspaces w WHERE w.project_id = ? ORDER BY w.is_primary DESC, w.id"
    ))?;
    let rows = statement.query_map([project_id], workspace_snapshot)?;
    Ok(json!(rows.collect::<rusqlite::Result<Vec<_>>>()?))
}

/// Reads the same workspace DTO for mutations and isolated tools.
pub(crate) fn snapshot(database: &Connection, id: &str) -> io::Result<Value> {
    database
        .query_row(
            &format!("SELECT {WORKSPACE_COLUMNS} FROM project_workspaces w WHERE w.id=?"),
            [id],
            workspace_snapshot,
        )
        .map_err(io::Error::other)
}

/// Reads the existing workspace journals so the desktop can display outstanding work offline.
pub(crate) fn pending(
    database: &Connection,
    project_id: &str,
    method: &str,
) -> rusqlite::Result<Value> {
    let sql = match method {
        "projectWorkspaces.creations.list" => "SELECT json_object('id', id, 'workspaceId', workspace_id,
            'projectId', project_id, 'sourceId', source_id, 'primaryWorkspaceId', primary_workspace_id,
            'projectPath', project_path, 'repositoryPath', repository_path, 'destinationPath', destination_path,
            'start', json(start_json), 'name', name, 'rootPath', root_path, 'state', state,
            'expectedHead', expected_head, 'expectedBranch', expected_branch,
            'gitConfirmed', json(CASE WHEN git_confirmed = 1 THEN 'true' ELSE 'false' END))
            FROM workspace_creations WHERE project_id = ? ORDER BY id",
        "projectWorkspaces.removals.list" => "SELECT json_object('id', id, 'workspaceId', workspace_id,
            'projectId', project_id, 'sourceId', source_id, 'primaryWorkspaceId', primary_workspace_id,
            'projectPath', project_path, 'repositoryPath', repository_path, 'workspacePath', workspace_path,
            'state', state, 'gitExitCode', git_exit_code, 'deferredState', deferred_state,
            'requestedAt', requested_at, 'blockedReason', blocked_reason,
            'force', json(CASE WHEN force = 1 THEN 'true' ELSE 'false' END))
            FROM workspace_removals WHERE project_id = ? ORDER BY id",
        "projectWorkspaces.moves.list" => "SELECT json_object('id', id, 'workspaceId', workspace_id,
            'projectId', project_id, 'sourceId', source_id, 'primaryWorkspaceId', primary_workspace_id,
            'projectPath', project_path, 'repositoryPath', repository_path, 'workspacePath', workspace_path,
            'destinationPath', destination_path, 'gitDirectory', git_directory, 'rootPath', root_path,
            'expectedHead', expected_head, 'expectedBranch', expected_branch, 'state', state,
            'gitExitCode', git_exit_code, 'primarySnapshot', json(primary_snapshot))
            FROM workspace_moves WHERE project_id = ? ORDER BY id",
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let mut statement = database.prepare(sql)?;
    let rows = statement.query_map([project_id], |row| row.get::<_, String>(0))?;
    let encoded = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    encoded
        .iter()
        .map(|value| serde_json::from_str::<Value>(value))
        .collect::<Result<Vec<_>, _>>()
        .map(|mut intents| {
            for intent in &mut intents {
                if let Some(fields) = intent.as_object_mut() {
                    if fields.get("primarySnapshot") == Some(&Value::Null) {
                        fields.remove("primarySnapshot");
                    }
                    if fields.get("deferredState") == Some(&Value::Null) {
                        for field in ["deferredState", "requestedAt", "blockedReason"] {
                            fields.remove(field);
                        }
                    }
                    if fields.get("force") == Some(&Value::Bool(false)) {
                        fields.remove("force");
                    }
                }
            }
            Value::Array(intents)
        })
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
}

/// Projects the same persisted flags used by workspace selection in the desktop.
fn workspace_snapshot(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(
        json!({"id": row.get::<_, String>(0)?, "projectId": row.get::<_, String>(1)?,
        "sourceId": row.get::<_, Option<String>>(2)?, "path": row.get::<_, String>(3)?,
        "name": row.get::<_, Option<String>>(4)?, "isPrimary": row.get::<_, bool>(5)?,
        "managed": row.get::<_, bool>(6)?, "removedAt": row.get::<_, Option<String>>(7)?,
        "composeUsed": row.get::<_, bool>(8)?, "workStatus": row.get::<_, String>(9)?,
        "completedAt": row.get::<_, Option<String>>(10)?,
        "removalPending": row.get::<_, bool>(11)?, "movePending": row.get::<_, bool>(12)?}),
    )
}

/// Looks up an available workspace and keeps source path hints subordinate to its identity.
pub(crate) fn execution(
    database: &Connection,
    source_id: &str,
    path: Option<&str>,
    workspace_id: Option<&str>,
    thread_id: Option<&str>,
) -> io::Result<Workspace> {
    resolve_workspace(database, source_id, path, workspace_id, thread_id, None)
}

/// Resolves a listed conversation's workspace without preparing execution permissions.
pub(crate) fn index_workspace(
    database: &Connection,
    source: &str,
    path: &str,
    thread: Option<&str>,
) -> io::Result<Workspace> {
    resolve_workspace(database, source, Some(path), None, thread, None)
}

/// Resolves only the primary workspace allocated to the exact pending discussion draft.
pub(crate) fn discussion_workspace(
    database: &Connection,
    source: &str,
    path: &str,
    workspace: &str,
    key: &str,
) -> io::Result<Workspace> {
    resolve_workspace(
        database,
        source,
        Some(path),
        Some(workspace),
        None,
        Some(key),
    )
}

/// Resolves frozen workspace ownership and configured context from the same cache snapshot.
fn resolve_workspace(
    database: &Connection,
    source_id: &str,
    path: Option<&str>,
    workspace_id: Option<&str>,
    thread_id: Option<&str>,
    discussion_key: Option<&str>,
) -> io::Result<Workspace> {
    let workspace = database
        .query_row(
            "SELECT w.id, w.project_id, w.source_id, w.path, p.preferences_json,
            CASE WHEN w.is_primary = 0 THEN p.path END,
            (SELECT json_group_array(path) FROM workspace_path_aliases WHERE workspace_id=w.id),
            (SELECT previous_path FROM workspace_thread_relocations WHERE workspace_id=w.id AND thread_id=?4), s.kind,
            p.kind='discussion', s.settings
         FROM project_workspaces w
         JOIN projects p ON p.id = w.project_id AND p.source_id = w.source_id
         JOIN sources s ON s.id = w.source_id
         WHERE w.source_id = ?1 AND w.removed_at IS NULL
           AND (p.kind='project' OR (p.kind='discussion' AND w.is_primary=1
             AND (?4 IS NOT NULL OR (?5 IS NOT NULL AND p.discussion_key=?5
               AND p.discussion_creation_cancelled=0 AND p.discussion_thread_id IS NULL))))
           AND ((w.is_primary = 1 AND w.path = p.path) OR (w.is_primary = 0 AND EXISTS (
               SELECT 1 FROM project_workspaces primary_ws WHERE primary_ws.project_id = p.id
                   AND primary_ws.source_id = p.source_id AND primary_ws.path = p.path
                   AND primary_ws.is_primary = 1 AND primary_ws.removed_at IS NULL)))
           AND (?2 IS NULL OR w.path = ?2) AND (?3 IS NULL OR w.id = ?3)
           AND (?4 IS NULL OR EXISTS (SELECT 1 FROM threads t WHERE t.id = ?4
                 AND t.project_id = w.project_id AND t.source_id = w.source_id
                 AND t.current_workspace_id = w.id AND t.cwd = w.path))
           AND NOT EXISTS (SELECT 1 FROM workspace_removals WHERE workspace_id = w.id)
           AND NOT EXISTS (SELECT 1 FROM workspace_moves WHERE workspace_id = w.id
                 OR (primary_snapshot IS NOT NULL AND project_id = w.project_id))",
            params![source_id, path, workspace_id, thread_id, discussion_key],
            |row| {
                Ok((
                    Workspace {
                        id: row.get(0)?,
                        project_id: row.get(1)?,
                        source_id: row.get(2)?,
                        path: row.get(3)?,
                        discussion: row.get(9)?,
                        primary_path: row.get(5)?,
                        path_aliases: serde_json::from_str(&row.get::<_, String>(6)?).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(error))
                        })?,
                        previous_thread_path: row.get(7)?,
                        context: crate::project_preferences::parse(row.get::<_, Option<String>>(4)?.as_deref())["context"].clone(),
                    },
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(10)?,
                ))
            },
        )
        .optional()
        .map_err(io::Error::other)?;
    let (workspace, kind, settings) = workspace.ok_or_else(|| {
        invalid("This execution requires an available project workspace on the selected source.")
    })?;
    if path.is_none() && workspace_id.is_none() && thread_id.is_none() {
        return Err(invalid(
            "New conversations require an explicit project path or workspace.",
        ));
    }
    SourcePaths::for_saved(&kind, &settings)?.validate(&workspace.path)?;
    Ok(workspace)
}

/// Matches the shared journal operations used by both application backends.
#[derive(Clone, Copy)]
pub(crate) enum Operation {
    Turn,
    Review,
    Compact,
    Rollback,
    Archive,
    Unarchive,
    Delete,
}

impl Operation {
    /// Preserves the persisted operation names.
    fn name(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Review => "review",
            Self::Compact => "compact",
            Self::Rollback => "rollback",
            Self::Archive => "archive",
            Self::Unarchive => "unarchive",
            Self::Delete => "delete",
        }
    }
}

/// Shares the durable guard with legacy and retains uncertainty if the engine loses a submission reply.
pub(crate) struct Reservation<'a> {
    database: &'a mut Connection,
    id: String,
    pub workspace: Workspace,
    transferred: bool,
}

impl<'a> Reservation<'a> {
    /// Checks the endpoint while this reservation prevents its source from being detached.
    pub fn verify_source(&self, source: &crate::native_runtime::Connected<'_>) -> io::Result<()> {
        if self.workspace.source_id != source.source_id {
            return Err(invalid(
                "The workspace reservation belongs to a different source.",
            ));
        }
        source.verify_current(self.database)
    }

    /// Validates and acquires the persisted identity in the same writer transaction.
    pub fn acquire(
        database: &'a mut Connection,
        source: &str,
        path: Option<&str>,
        workspace: Option<&str>,
        thread: Option<&str>,
        operation: Operation,
    ) -> io::Result<Self> {
        Self::acquire_inner(database, source, path, workspace, thread, operation, None)
    }

    /// Reserves initial identity allocation only for the matching personal draft.
    pub fn acquire_discussion(
        database: &'a mut Connection,
        source: &str,
        path: &str,
        workspace: &str,
        key: &str,
    ) -> io::Result<Self> {
        Self::acquire_inner(
            database,
            source,
            Some(path),
            Some(workspace),
            None,
            Operation::Turn,
            Some(key),
        )
    }

    /// Checks the workspace and installs the reservation before any engine request can mutate it.
    fn acquire_inner(
        database: &'a mut Connection,
        source: &str,
        path: Option<&str>,
        workspace: Option<&str>,
        thread: Option<&str>,
        operation: Operation,
        key: Option<&str>,
    ) -> io::Result<Self> {
        let id = Uuid::new_v4().to_string();
        let transaction = database
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        let workspace = resolve_workspace(&transaction, source, path, workspace, thread, key)?;
        let maintenance = transaction.query_row("SELECT EXISTS(SELECT 1 FROM workspace_moves
            WHERE source_id=?1 AND state IN ('preparing','submitting'))
            OR EXISTS(SELECT 1 FROM workspace_removals WHERE source_id=?1 AND state IN ('preparing','submitting')
                AND (deferred_state IS NULL OR deferred_state='processing'))", [source], |row| row.get::<_,bool>(0))
            .map_err(io::Error::other)?;
        if maintenance {
            return Err(invalid(
                "Workspace maintenance is in progress on this source.",
            ));
        }
        transaction
            .execute(
                "INSERT INTO workspace_execution_reservations
            (id, workspace_id, project_id, source_id, cwd, thread_id, state, operation)
            VALUES (?, ?, ?, ?, ?, ?, 'preparing', ?)",
                params![
                    id,
                    workspace.id,
                    workspace.project_id,
                    workspace.source_id,
                    workspace.path,
                    thread,
                    operation.name(),
                ],
            )
            .map_err(io::Error::other)?;
        transaction.commit().map_err(io::Error::other)?;
        Ok(Self {
            database,
            id,
            workspace,
            transferred: false,
        })
    }

    /// Records intent before an external create or turn start can execute.
    pub fn submitting(&self) -> io::Result<()> {
        self.dispatch(None)
    }

    /// Commits the chat receipt and the existing workspace dispatch fence together.
    pub fn submit_chat(
        &mut self,
        send: &crate::native_chat_send::TurnSend,
        thread_id: Option<&str>,
    ) -> io::Result<()> {
        let transaction = self
            .database
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        send.dispatch(
            &transaction,
            &self.workspace.source_id,
            thread_id,
            None,
            Some(&self.id),
        )?;
        dispatch_reservation(&transaction, &self.id, None)?;
        transaction.commit().map_err(io::Error::other)
    }

    /// Releases the reservation only when Codex rejected it before assigning a turn.
    pub fn reject_chat(mut self, send: &crate::native_chat_send::TurnSend) -> io::Result<()> {
        let transaction = self
            .database
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        let released = transaction
            .execute(
                "DELETE FROM workspace_execution_reservations
                 WHERE id = ? AND state = 'submitting' AND turn_id IS NULL",
                [&self.id],
            )
            .map_err(io::Error::other)?;
        if released == 1 {
            send.rejected(&transaction)?;
        }
        transaction.commit().map_err(io::Error::other)?;
        self.transferred = released == 1;
        Ok(())
    }

    /// Records the exact expected tip before issuing a history rollback.
    pub fn dispatch(&self, expected_tip: Option<&str>) -> io::Result<()> {
        dispatch_reservation(self.database, &self.id, expected_tip)
    }

    /// Records positive destructive acknowledgement before cache cleanup.
    pub fn confirmed_removal(&self) -> io::Result<()> {
        let rows = self
            .database
            .execute(
                "UPDATE workspace_execution_reservations SET acknowledged = 1
            WHERE id=? AND operation IN ('delete','rollback') AND state='submitting'",
                [&self.id],
            )
            .map_err(io::Error::other)?;
        if rows != 1 {
            return Err(invalid(
                "The operation is no longer awaiting removal confirmation.",
            ));
        }
        Ok(())
    }

    /// Publishes a synchronous mutation while releasing its guard on the same writer transaction.
    pub fn finish<T>(mut self, write: impl FnOnce(&Connection) -> io::Result<T>) -> io::Result<T> {
        let tx = self
            .database
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        let rows = tx.execute("DELETE FROM workspace_execution_reservations WHERE id=? AND state='submitting'
            AND (operation IN ('archive','unarchive') OR (operation IN ('delete','rollback') AND acknowledged=1))",
            [&self.id]).map_err(io::Error::other)?;
        if rows != 1 {
            return Err(invalid("The completed operation's reservation changed."));
        }
        let result = write(&tx)?;
        tx.commit().map_err(io::Error::other)?;
        self.transferred = true;
        Ok(result)
    }

    /// Clears the persistent rebind marker only after Codex confirmed the new directory and policy.
    pub fn rebound(&self, thread: &str) -> io::Result<()> {
        if let Some(previous) = &self.workspace.previous_thread_path {
            let rows = self.database.execute("DELETE FROM workspace_thread_relocations WHERE thread_id=? AND workspace_id=? AND previous_path=?",
                params![thread,self.workspace.id,previous]).map_err(io::Error::other)?;
            if rows != 1 {
                return Err(invalid(
                    "The workspace relocation changed before confirmation.",
                ));
            }
        }
        Ok(())
    }

    /// Binds a confirmed creation and releases its guard in one SQLite transaction.
    pub fn created(
        mut self,
        thread: &Value,
        send: Option<&crate::native_chat_send::TurnSend>,
    ) -> io::Result<()> {
        let transaction = self
            .database
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        let released = transaction
            .execute(
                "DELETE FROM workspace_execution_reservations
            WHERE id = ? AND state = 'submitting' AND thread_id IS NULL",
                [&self.id],
            )
            .map_err(io::Error::other)?;
        if released != 1 {
            return Err(invalid(
                "New conversation no longer owns its workspace reservation.",
            ));
        }
        crate::native_profile::write_thread(&transaction, &self.workspace, thread)?;
        if self.workspace.discussion {
            crate::native_discussions::confirm(&transaction, &self.workspace, thread)?;
        }
        if let Some(send) = send {
            send.created(&transaction, crate::native_runtime::required(thread, "id")?)?;
        }
        transaction.commit().map_err(io::Error::other)?;
        self.transferred = true;
        Ok(())
    }

    /// Transfers a confirmed turn to the lifecycle observers, including completion before the RPC reply.
    pub fn acknowledge(
        mut self,
        turn_id: &str,
        send: Option<&crate::native_chat_send::TurnSend>,
    ) -> io::Result<()> {
        let transaction = self
            .database
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        let confirmed = acknowledge_turn(&transaction, &self.id, turn_id, false)
            .map_err(io::Error::other)?;
        if let Some(send) = send {
            // A correlated completion can retire this reservation before the RPC reply arrives.
            send.accepted(&transaction, turn_id)?;
        } else if !confirmed {
            return Err(invalid(
                "Turn response does not match the reserved workspace execution.",
            ));
        }
        transaction.commit().map_err(io::Error::other)?;
        self.transferred = true;
        Ok(())
    }

    /// Marks compaction accepted while keeping its guard until Codex supplies the matching turn.
    pub fn acknowledge_compaction(mut self) -> io::Result<()> {
        let transaction = self
            .database
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        let rows = transaction
            .execute(
                "UPDATE workspace_execution_reservations SET acknowledged=1
             WHERE id=?1 AND operation='compact' AND state IN ('submitting','running','completed')",
                [&self.id],
            )
            .map_err(io::Error::other)?;
        if rows != 1 {
            return Err(invalid(
                "Compaction no longer owns its workspace reservation.",
            ));
        }
        transaction
            .execute(
                "DELETE FROM workspace_execution_reservations WHERE id=?1 AND state='completed'",
                [&self.id],
            )
            .map_err(io::Error::other)?;
        transaction.commit().map_err(io::Error::other)?;
        self.transferred = true;
        Ok(())
    }
}

impl Drop for Reservation<'_> {
    /// Releases an unsubmitted operation while preserving any ambiguous external effect.
    fn drop(&mut self) {
        if self.transferred {
            return;
        }
        let result = self
            .database
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .and_then(|transaction| {
                transaction.execute(
                    "DELETE FROM workspace_execution_reservations
                WHERE id = ? AND state IN ('preparing', 'completed')",
                    [&self.id],
                )?;
                transaction.execute(
                    "UPDATE workspace_execution_reservations SET state = 'uncertain' WHERE id = ?
                     AND (operation <> 'turn' OR acknowledged = 0)",
                    [&self.id],
                )?;
                transaction.commit()
            });
        if let Err(error) = result {
            eprintln!("Unable to preserve local workspace reservation: {error}");
        }
    }
}

/// Moves a preparing reservation to the point after which dispatch may have occurred.
fn dispatch_reservation(
    database: &Connection,
    reservation_id: &str,
    expected_tip: Option<&str>,
) -> io::Result<()> {
    let rows = database
        .execute(
            "UPDATE workspace_execution_reservations SET state = 'submitting', turn_id = ?1
             WHERE id = ?2 AND state = 'preparing'",
            params![expected_tip, reservation_id],
        )
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid("Workspace execution is no longer preparing."));
    }
    Ok(())
}

/// Transfers an acknowledged turn to the lifecycle and captures its workspace context.
pub(crate) fn acknowledge_turn(
    database: &Connection,
    reservation_id: &str,
    turn_id: &str,
    terminal: bool,
) -> rusqlite::Result<bool> {
    let rows = database.execute(
        "UPDATE workspace_execution_reservations SET turn_id = ?2,
         acknowledged = 1, state = CASE WHEN state = 'completed' OR ?3 THEN 'completed' ELSE 'running' END
         WHERE id = ?1 AND thread_id IS NOT NULL AND (turn_id IS NULL OR turn_id = ?2)",
        params![reservation_id, turn_id, terminal],
    )?;
    if rows == 0 {
        return Ok(false);
    }
    capture_context(database, reservation_id)?;
    database.execute(
        "DELETE FROM workspace_execution_reservations WHERE id = ? AND state = 'completed'",
        [reservation_id],
    )?;
    Ok(true)
}

/// Tracks only matching observations and preserves history independently of future workspace selection.
pub(crate) fn observe(
    database: &mut Connection,
    event: &Value,
    raw_turn: &Value,
) -> rusqlite::Result<()> {
    let source = event["sourceId"].as_str().unwrap_or_default();
    let thread = event["threadId"].as_str().unwrap_or_default();
    let turn = event["turnId"].as_str().unwrap_or_default();
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let completed = event["type"] == "turn.completed";
    if completed {
        transaction.execute(
            "UPDATE workspace_execution_reservations SET state = 'completed'
            WHERE source_id = ? AND thread_id = ? AND turn_id = ?
            AND operation IN ('turn','review','compact')",
            params![source, thread, turn],
        )?;
    } else {
        transaction.execute("UPDATE workspace_execution_reservations SET turn_id = ?3, state = 'running'
            WHERE source_id = ?1 AND thread_id = ?2 AND turn_id IS NULL
              AND operation IN ('turn', 'review', 'compact') AND state IN ('submitting', 'uncertain')",
            params![source, thread, turn])?;
    }
    let reservation = transaction
        .query_row(
            "SELECT id FROM workspace_execution_reservations
        WHERE source_id = ? AND thread_id = ? AND turn_id = ?
        AND operation IN ('turn','review','compact')",
            params![source, thread, turn],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if let Some(id) = reservation {
        capture_context(&transaction, &id)?;
        // Store the correlated turn before releasing its reservation so a late event cannot recreate rolled-back history.
        if completed
            && raw_turn["id"] == turn
            && raw_turn["items"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        {
            if let Err(error) = crate::native_profile::upsert_turns(
                &transaction,
                thread,
                source,
                std::slice::from_ref(raw_turn),
            ) {
                eprintln!("Unable to save the completed native turn: {error}");
            } else {
                transaction.execute("UPDATE threads SET newest_turn_id=?1,oldest_turn_id=COALESCE(oldest_turn_id,?1)
                    WHERE id=?2 AND source_id=?3", params![turn,thread,source])?;
            }
        }
        transaction.execute(
            "DELETE FROM workspace_execution_reservations
            WHERE id = ? AND state = 'completed' AND acknowledged = 1",
            [&id],
        )?;
    }
    if raw_turn["id"] == turn {
        crate::native_chat_send::observe_turn(&transaction, source, thread, raw_turn)?;
    }
    transaction.commit()
}

/// Captures the same immutable join used by the desktop and rejects a conflicting existing context.
pub(crate) fn capture_context(database: &Connection, id: &str) -> rusqlite::Result<()> {
    let conflict = database.query_row(
        "SELECT EXISTS(SELECT 1 FROM workspace_execution_reservations r
        JOIN turn_workspace_contexts c ON c.thread_id = r.thread_id AND c.turn_id = r.turn_id
        WHERE r.id = ? AND (c.source_id != r.source_id OR c.project_id != r.project_id
         OR c.workspace_id != r.workspace_id OR c.cwd != r.cwd))",
        [id],
        |row| row.get::<_, bool>(0),
    )?;
    if conflict {
        return Err(rusqlite::Error::InvalidQuery);
    }
    database.execute(
        "INSERT OR IGNORE INTO turn_workspace_contexts
        (source_id, thread_id, turn_id, project_id, workspace_id, cwd)
        SELECT source_id, thread_id, turn_id, project_id, workspace_id, cwd
        FROM workspace_execution_reservations WHERE id = ? AND operation = 'turn'
        AND thread_id IS NOT NULL AND turn_id IS NOT NULL",
        [id],
    )?;
    Ok(())
}
