use std::io;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_workspace::Workspace;
use crate::{application_catalog, cache_profile};

const THREAD_COLUMNS: &str = "id, session_id, parent_thread_id, source_id, cwd, branch_name,
    codex_title, custom_title, title, preview, model, reasoning_effort, status, is_archived,
    thread_source, agent_nickname, agent_role, sub_agent_source_json, updated_at,
    (SELECT p.id FROM projects p WHERE p.id=t.project_id AND p.kind='discussion' AND p.source_id IS t.source_id)";

/// Opens the existing shared profile for atomic, foreign-key-checked writes.
pub(crate) fn write_connection(path: &Path) -> io::Result<Connection> {
    let database =
        cache_profile::open(path, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(io::Error::other)?;
    database
        .busy_timeout(cache_profile::BUSY_TIMEOUT)
        .map_err(io::Error::other)?;
    database
        .pragma_update(None, "foreign_keys", "ON")
        .map_err(io::Error::other)?;
    Ok(database)
}

/// Formats Codex's Unix timestamps with the same ISO representation as cached rows.
pub(crate) fn timestamp(database: &Connection, value: &Value) -> Option<String> {
    if let Some(iso) = value.as_str() {
        return database
            .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?)", [iso], |row| {
                row.get(0)
            })
            .ok()
            .flatten();
    }
    let seconds = value.as_f64()?;
    if seconds <= 0.0 {
        return None;
    }
    database
        .query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?, 'unixepoch')",
            [seconds],
            |row| row.get(0),
        )
        .ok()
        .flatten()
}

/// Loads an indexed thread without reopening the source or assigning ownership.
pub(crate) fn thread(database: &Connection, id: &str) -> io::Result<Option<Value>> {
    database
        .query_row(
            &format!("SELECT {THREAD_COLUMNS} FROM threads t WHERE id = ?"),
            [id],
            cached_thread,
        )
        .optional()
        .map_err(io::Error::other)
}

/// Reads both archived and active descendant metadata within the same source, including orphans.
pub(crate) fn descendants(
    database: &Connection,
    root: &str,
    source: Option<&str>,
) -> io::Result<Vec<Value>> {
    let mut statement = database
        .prepare(&format!(
            "WITH RECURSIVE descendants(id) AS (
            SELECT ?1
            UNION SELECT t.id FROM threads t JOIN descendants d ON t.parent_thread_id=d.id
              WHERE t.source_id IS ?2
            UNION SELECT t.id FROM threads t JOIN descendants d ON
              CASE WHEN json_valid(t.sub_agent_source_json) THEN
                json_extract(t.sub_agent_source_json,'$.parentThreadId') END=d.id
              WHERE t.source_id IS ?2 AND t.parent_thread_id IS NULL
         ) SELECT {THREAD_COLUMNS} FROM threads t
           WHERE id IN (SELECT id FROM descendants WHERE id<>?1)
           ORDER BY is_archived, updated_at DESC, id"
        ))
        .map_err(io::Error::other)?;
    let rows = statement
        .query_map(params![root, source], cached_thread)
        .map_err(io::Error::other)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(io::Error::other)
}

/// Reads the cached conversations for personal environments, retaining archived and orphan history.
pub(crate) fn discussion_threads(
    database: &Connection,
    environment: Option<&str>,
    archived: Option<bool>,
) -> io::Result<Vec<Value>> {
    let mut statement = database
        .prepare(&format!(
            "SELECT {THREAD_COLUMNS} FROM threads t
         WHERE (?1 IS NULL OR t.project_id=?1) AND (?2 IS NULL OR t.is_archived=?2)
           AND t.parent_thread_id IS NULL AND t.sub_agent_source_json IS NULL
           AND COALESCE(t.thread_source,'') NOT LIKE 'subAgent%'
           AND EXISTS(SELECT 1 FROM projects p WHERE p.id=t.project_id
               AND p.kind='discussion' AND p.source_id IS t.source_id)
         ORDER BY t.updated_at DESC,t.id"
        ))
        .map_err(io::Error::other)?;
    let rows = statement
        .query_map(params![environment, archived], cached_thread)
        .map_err(io::Error::other)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(io::Error::other)
}

/// Reads cached history in stable Node order, with an optional window for interactive scrolling.
pub(crate) fn turn_window(
    db: &Connection,
    thread: &str,
    before: Option<&str>,
    limit: Option<usize>,
) -> io::Result<(Vec<Value>, bool)> {
    let row_limit = match limit {
        Some(limit) => i64::try_from(limit + 1).map_err(io::Error::other)?,
        None => -1,
    };
    let mut statement = db.prepare("SELECT t.raw_json,c.source_id,c.project_id,c.workspace_id,c.cwd
        FROM turns t LEFT JOIN turn_workspace_contexts c ON c.thread_id=t.thread_id AND c.turn_id=t.id
        WHERE t.thread_id=?1 AND (?2 IS NULL OR (COALESCE(t.started_at,''),COALESCE(t.completed_at,''),t.id) < (
            SELECT COALESCE(a.started_at,''),COALESCE(a.completed_at,''),a.id FROM turns a WHERE a.thread_id=?1 AND a.id=?2))
        ORDER BY t.started_at DESC,t.completed_at DESC,t.id DESC LIMIT ?3").map_err(io::Error::other)?;
    let mut turns = statement
        .query_map(params![thread, before, row_limit], |row| {
            turn_row(thread, row)
        })
        .map_err(io::Error::other)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;
    let more = limit.is_some_and(|limit| turns.len() > limit);
    if let Some(limit) = limit {
        turns.truncate(limit);
    }
    turns.reverse();
    Ok((turns, more))
}

/// Hydrates the exact live page with immutable workspace contexts and richer cached items.
pub(crate) fn page_turns(
    db: &Connection,
    thread: &str,
    ordered: &[Value],
) -> io::Result<Vec<Value>> {
    let ids: Vec<_> = ordered
        .iter()
        .filter_map(|turn| string(&turn["id"]))
        .collect();
    let mut statement = db
        .prepare(
            "SELECT t.raw_json,c.source_id,c.project_id,c.workspace_id,c.cwd
        FROM json_each(?2) ids JOIN turns t ON t.id=ids.value AND t.thread_id=?1
        LEFT JOIN turn_workspace_contexts c ON c.thread_id=t.thread_id AND c.turn_id=t.id
        ORDER BY CAST(ids.key AS INTEGER)",
        )
        .map_err(io::Error::other)?;
    let turns = statement
        .query_map(params![thread, json!(ids).to_string()], |row| {
            turn_row(thread, row)
        })
        .map_err(io::Error::other)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;
    if turns.len() == ordered.len() {
        return Ok(turns);
    }
    let by_id: std::collections::BTreeMap<_, _> = turns
        .iter()
        .filter_map(|turn| string(&turn["id"]).map(|id| (id, turn)))
        .collect();
    Ok(ordered
        .iter()
        .map(|turn| {
            by_id
                .get(turn["id"].as_str().unwrap_or_default())
                .map(|value| (*value).clone())
                .unwrap_or_else(|| sanitized_turn(turn))
        })
        .collect())
}

/// Keeps historical context outside the untrusted raw payload.
fn turn_row(thread: &str, row: &Row<'_>) -> rusqlite::Result<Value> {
    let mut turn = sanitized_turn(&decode(row.get(0)?));
    if let Some(source) = row.get::<_, Option<String>>(1)? {
        turn["openCodexUiWorkspace"] = json!({"threadId":thread,"turnId":turn["id"],"sourceId":source,
            "projectId":row.get::<_,String>(2)?,"workspaceId":row.get::<_,String>(3)?,"cwd":row.get::<_,String>(4)?});
    }
    Ok(turn)
}

/// Removes engine-supplied data that can only be trusted from the app's cache.
pub(crate) fn sanitized_turn(turn: &Value) -> Value {
    let mut turn = turn.clone();
    if let Some(fields) = turn.as_object_mut() {
        fields.remove("openCodexUiWorkspace");
    }
    turn
}

/// Writes history inside the caller's transaction without replacing richer terminal snapshots.
pub(crate) fn upsert_turns(
    database: &Connection,
    thread: &str,
    source: &str,
    turns: &[Value],
) -> io::Result<()> {
    if !database
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM threads WHERE id = ? AND source_id = ?)",
            params![thread, source],
            |row| row.get::<_, bool>(0),
        )
        .map_err(io::Error::other)?
    {
        return Err(invalid(
            "The thread no longer belongs to the source supplying history.",
        ));
    }
    for turn in turns {
        let Some(id) = string(&turn["id"]) else {
            continue;
        };
        let raw = sanitized_turn(turn);
        let count = turn["items"].as_array().map(Vec::len).unwrap_or_default();
        database.execute("INSERT INTO turns (thread_id, id, status, started_at, completed_at,
                duration_ms, item_count, raw_json, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
            ON CONFLICT(thread_id, id) DO UPDATE SET status=excluded.status,
                started_at=COALESCE(excluded.started_at, turns.started_at),
                completed_at=COALESCE(excluded.completed_at, turns.completed_at),
                duration_ms=COALESCE(excluded.duration_ms, turns.duration_ms), item_count=excluded.item_count,
                raw_json=excluded.raw_json, updated_at=excluded.updated_at
            WHERE excluded.item_count >= turns.item_count
              AND (turns.status IS NULL OR turns.status = 'inProgress' OR excluded.status = turns.status)",
            params![thread, id, turn["status"].as_str(), timestamp(database, &turn["startedAt"]),
                timestamp(database, &turn["completedAt"]), turn["durationMs"].as_i64(), count as i64, raw.to_string()])
            .map_err(io::Error::other)?;
    }
    Ok(())
}

/// Reads project chat list rows, retaining orphaned threads independently of source availability.
pub(crate) fn threads(
    database: &Connection,
    path: Option<&str>,
    source: Option<&str>,
    archived: bool,
    search: Option<&str>,
) -> io::Result<Vec<Value>> {
    let mut statement = database.prepare(&format!("SELECT {THREAD_COLUMNS} FROM threads t
        WHERE t.is_archived = ?1 AND (?2 IS NULL OR t.source_id = ?2)
          AND t.parent_thread_id IS NULL AND t.sub_agent_source_json IS NULL
          AND (?3 IS NULL OR EXISTS (SELECT 1 FROM projects p WHERE p.id = t.project_id AND p.path = ?3))
          AND (?4 IS NULL OR instr(lower(t.title), lower(?4)) > 0 OR instr(lower(t.preview), lower(?4)) > 0)
        ORDER BY t.updated_at DESC, t.id")).map_err(io::Error::other)?;
    let rows = statement
        .query_map(params![archived, source, path, search], cached_thread)
        .map_err(io::Error::other)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(io::Error::other)
}

/// Persists source-owned thread metadata without rewriting existing project and workspace bindings.
pub(crate) fn write_thread(
    database: &Connection,
    workspace: &Workspace,
    thread: &Value,
) -> io::Result<()> {
    let id = string(&thread["id"]).ok_or_else(|| invalid("Codex returned no thread ID."))?;
    if thread["projectPath"].as_str() != Some(&workspace.path)
        || thread["sourceId"].as_str() != Some(&workspace.source_id)
    {
        return Err(invalid(
            "Codex returned a thread outside the reserved workspace.",
        ));
    }
    let subagent = thread
        .get("subAgentSource")
        .filter(|value| !value.is_null())
        .map(Value::to_string);
    let changes = database.execute("INSERT INTO threads
        (id, source_id, project_id, current_workspace_id, cwd, codex_title, title, preview,
         model, reasoning_effort, status, updated_at, session_id, branch_name, is_archived,
         parent_thread_id, thread_source, agent_nickname, agent_role, sub_agent_source_json)
        SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20
        WHERE EXISTS(SELECT 1 FROM project_workspaces WHERE id = ?4 AND project_id = ?3
            AND source_id = ?2 AND path = ?5 AND removed_at IS NULL)
        ON CONFLICT(id) DO UPDATE SET
         codex_title=excluded.codex_title, title=COALESCE(NULLIF(threads.custom_title, ''), excluded.title),
         preview=excluded.preview, status=excluded.status,
         updated_at=MAX(COALESCE(threads.updated_at, ''), COALESCE(excluded.updated_at, '')),
         session_id=COALESCE(excluded.session_id, threads.session_id), branch_name=excluded.branch_name
        WHERE threads.source_id IS excluded.source_id AND threads.project_id IS excluded.project_id
          AND threads.current_workspace_id IS excluded.current_workspace_id AND threads.cwd IS excluded.cwd",
        params![id, workspace.source_id, workspace.project_id, workspace.id, workspace.path,
            thread["codexTitle"].as_str().unwrap_or_default(), thread["title"].as_str().unwrap_or_default(),
            thread["preview"].as_str(), thread["model"].as_str(), thread["reasoningEffort"].as_str(),
            thread["status"].as_str(), thread["updatedAt"].as_str(), thread["sessionId"].as_str(),
            thread["branchName"].as_str(), thread["isArchived"] == true, thread["parentThreadId"].as_str(),
            thread["threadSource"].as_str(), thread["agentNickname"].as_str(), thread["agentRole"].as_str(), subagent])
        .map_err(io::Error::other)?;
    if changes != 1 {
        return Err(invalid(
            "Thread source or workspace conflicts with its persisted association.",
        ));
    }
    Ok(())
}

/// Combines persisted project metadata with the existing Electron open-project event.
pub(crate) fn project(
    path: &Path,
    source: Option<&str>,
    requested_path: &str,
) -> io::Result<Value> {
    let projects = application_catalog::projects(path)?;
    let mut matches = projects.as_array().into_iter().flatten().filter(|project| {
        project["path"].as_str() == Some(requested_path) && project["sourceId"].as_str() == source
    });
    matches
        .next()
        .cloned()
        .ok_or_else(|| invalid("The requested project is not registered on this source."))
}

/// Includes all live workspaces when querying a logical project's conversation catalogue.
pub(crate) fn project_paths(
    database: &Connection,
    path: &str,
    source: &str,
) -> io::Result<Vec<String>> {
    let mut query = database
        .prepare(
            "SELECT w.path FROM project_workspaces w JOIN projects p ON p.id=w.project_id
        WHERE p.path=? AND p.source_id=? AND w.source_id=p.source_id AND w.removed_at IS NULL
        ORDER BY w.is_primary DESC,w.id",
        )
        .map_err(io::Error::other)?;
    let paths = query
        .query_map(params![path, source], |row| row.get::<_, String>(0))
        .map_err(io::Error::other)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(io::Error::other)?;
    Ok(if paths.is_empty() {
        vec![path.to_owned()]
    } else {
        paths
    })
}

/// Records composer choices for the persisted thread used on the subsequent turn.
pub(crate) fn composer(database: &Connection, id: &str, settings: &Value) -> io::Result<Value> {
    let change = database.execute("UPDATE threads SET model = ?, reasoning_effort = ? WHERE id = ? AND source_id IS NOT NULL",
        params![settings["model"].as_str(), settings["reasoningEffort"].as_str(), id]).map_err(io::Error::other)?;
    if change != 1 {
        return Err(invalid("The thread has no available source."));
    }
    Ok(json!({"ok": true}))
}

/// Projects the existing thread record without consulting a global active project or source.
fn cached_thread(row: &Row<'_>) -> rusqlite::Result<Value> {
    let path: Option<String> = row.get(4)?;
    let mut thread = json!({"id": row.get::<_, String>(0)?, "sessionId": row.get::<_, Option<String>>(1)?,
        "parentThreadId": row.get::<_, Option<String>>(2)?, "sourceId": row.get::<_, Option<String>>(3)?,
        "projectPath": path, "projectName": path.as_deref().and_then(path_name),
        "branchName": row.get::<_, Option<String>>(5)?, "codexTitle": row.get::<_, String>(6)?,
        "customTitle": row.get::<_, Option<String>>(7)?, "title": row.get::<_, String>(8)?,
        "preview": row.get::<_, Option<String>>(9)?.unwrap_or_default(), "model": row.get::<_, Option<String>>(10)?,
        "reasoningEffort": row.get::<_, Option<String>>(11)?, "isArchived": row.get::<_, bool>(13)?,
        "threadSource": row.get::<_, Option<String>>(14)?, "agentNickname": row.get::<_, Option<String>>(15)?,
        "agentRole": row.get::<_, Option<String>>(16)?, "subAgentSource": decode(row.get(17)?),
        "updatedAt": row.get::<_, Option<String>>(18)?.filter(|time| !time.is_empty()), "canAcceptDirectInput": null});
    if let Some(status) = row.get::<_, Option<String>>(12)? {
        thread["status"] = json!(status);
    }
    if let Some(environment) = row.get::<_, Option<String>>(19)? {
        thread["discussionEnvironmentId"] = json!(environment);
    }
    Ok(thread)
}

/// Decodes profile JSON that was already persisted by either backend.
fn decode(value: Option<String>) -> Value {
    value
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default()
}

/// Reads a nonempty string without coercing untrusted data into an identifier.
pub(crate) fn string(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.is_empty())
}

/// Reads the terminal directory name without applying host path rules to remote records.
pub(crate) fn path_name(path: &str) -> Option<&str> {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
}
