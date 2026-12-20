use std::io;

use rusqlite::{Connection, Params, params};
use serde_json::Value;

use crate::cache_profile;
use crate::native_profile::string;
use crate::native_runtime::{Context, required};

/// Reads the persisted data requested by the chat and project views during navigation.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
    match method {
        "threads.workspace.history" => rows(
            &database,
            "SELECT event_json FROM workspace_transition_history WHERE thread_id = ? ORDER BY sequence",
            [required(request, "threadId")?],
        ),
        "threads.collaboration.list" => collaboration(&database, request),
        _ => Err(crate::application_wire::invalid("Unknown desktop read.")),
    }
}

/// Reads conversation collaboration events from the same source-aware query as the legacy backend.
fn collaboration(database: &Connection, request: &Value) -> io::Result<Value> {
    let limit = request["limit"].as_i64().unwrap_or(2000).clamp(1, 10000);
    rows(database, "WITH RECURSIVE descendants(id) AS (
         SELECT ?5 WHERE ?5 IS NOT NULL
         UNION SELECT threads.id FROM threads JOIN descendants ON threads.parent_thread_id = descendants.id
               WHERE threads.source_id = ?1
       ) SELECT json_object('id', e.id, 'sourceId', e.source_id, 'threadId', e.thread_id, 'turnId', e.turn_id,
          'callId', e.call_id, 'action', e.action, 'toolName', e.tool_name,
          'senderThreadId', e.sender_thread_id, 'senderAgentPath', e.sender_agent_path,
          'receiverThreadIds', json(e.receiver_thread_ids_json), 'receiverAgentPaths', json(e.receiver_agent_paths_json),
          'prompt', e.prompt, 'result', e.result, 'taskName', e.task_name, 'model', e.model,
          'reasoningEffort', e.reasoning_effort, 'agentRole', e.agent_role, 'forkTurns', json(e.fork_turns_json),
          'status', e.status, 'targetAgentStatuses', json(e.target_agent_statuses_json), 'evidence', json(e.evidence_json))
       FROM collaboration_events e WHERE e.source_id = ?1
         AND (?2 IS NULL OR e.thread_id = ?2) AND (?3 IS NULL OR e.sender_thread_id = ?3)
         AND (?4 IS NULL OR EXISTS (SELECT 1 FROM json_each(e.receiver_thread_ids_json) WHERE value = ?4))
         AND (?5 IS NULL OR e.thread_id IN descendants OR e.sender_thread_id IN descendants
           OR EXISTS (SELECT 1 FROM json_each(e.receiver_thread_ids_json) WHERE value IN descendants))
       ORDER BY e.first_observed_at, e.sequence LIMIT ?6", params![required(request, "sourceId")?,
        string(&request["threadId"]), string(&request["senderThreadId"]), string(&request["receiverThreadId"]),
        string(&request["rootThreadId"]), limit]).map(crate::native_thread_hierarchy::suppress)
}

/// Collects JSON projections from static, parameterized SQLite queries.
fn rows(database: &Connection, sql: &str, parameters: impl Params) -> io::Result<Value> {
    let mut statement = database.prepare(sql).map_err(io::Error::other)?;
    let mapped = statement
        .query_map(parameters, |row| row.get::<_, String>(0))
        .map_err(io::Error::other)?;
    let encoded = mapped
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(io::Error::other)?;
    encoded
        .iter()
        .map(|encoded| serde_json::from_str(encoded))
        .collect::<Result<Vec<_>, _>>()
        .map(Value::Array)
        .map_err(io::Error::other)
}
