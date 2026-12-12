use std::io;

use rusqlite::{Connection, Params, params};
use serde_json::{Value, json};

use crate::native_profile::{string, timestamp};
use crate::native_runtime::{Context, required};
use crate::{application_catalog::Source, cache_profile};

/// Reads the persisted data requested by the chat and project views during navigation.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
    match method {
        "messageRendering.read" => rendering(&database, &request["context"]),
        "threads.workspace.history" => rows(
            &database,
            "SELECT event_json FROM workspace_transition_history WHERE thread_id = ? ORDER BY sequence",
            [required(request, "threadId")?],
        ),
        "threads.collaboration.list" => collaboration(&database, request),
        "projectGoals.list" => goals(&database, request),
        "usage.read" => usage(context, &database, string(&request["sourceId"])),
        _ => Err(crate::application_wire::invalid("Unknown desktop read.")),
    }
}

/// Reads nullable overrides without turning inheritance into a false value.
fn rendering(database: &Connection, context: &Value) -> io::Result<Value> {
    rows(
        database,
        "SELECT json_object('turnId', turn_id, 'itemId', item_id,
        'markdown', json(CASE markdown WHEN 1 THEN 'true' WHEN 0 THEN 'false' ELSE 'null' END),
        'math', json(CASE math WHEN 1 THEN 'true' WHEN 0 THEN 'false' ELSE 'null' END))
        FROM message_rendering WHERE thread_id = ? AND source_key = ? ORDER BY turn_id, item_id",
        params![
            required(context, "threadId")?,
            context["sourceId"].to_string()
        ],
    )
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
        string(&request["rootThreadId"]), limit])
}

/// Projects the current goal metadata and preserves the existing status ordering.
fn goals(database: &Connection, request: &Value) -> io::Result<Value> {
    rows(database, "SELECT json_object('id', id, 'projectId', project_id, 'name', name, 'objective', objective,
        'tokenBudget', token_budget, 'status', status, 'isArchived', json(CASE is_archived WHEN 1 THEN 'true' ELSE 'false' END),
        'sourceId', source_id, 'threadId', thread_id, 'workspaceId', workspace_id, 'cwd', cwd, 'tokensUsed', tokens_used,
        'timeUsedSeconds', time_used_seconds, 'launchedAt', launched_at, 'pausedAt', paused_at,
        'completedAt', completed_at, 'archivedAt', archived_at, 'lastSyncedAt', last_synced_at,
        'createdAt', created_at, 'updatedAt', updated_at)
        FROM project_goals WHERE project_id = ?1 AND (?2 = 1 OR is_archived = 0)
        ORDER BY CASE status WHEN 'active' THEN 0 WHEN 'paused' THEN 1 WHEN 'draft' THEN 2
          WHEN 'blocked' THEN 3 WHEN 'usageLimited' THEN 4 WHEN 'budgetLimited' THEN 5 WHEN 'complete' THEN 6
          WHEN 'error' THEN 7 ELSE 8 END, updated_at DESC, created_at, id",
        params![required(request, "projectId")?, request["includeArchived"] == true])
}

/// Reads optional account quotas from Codex without requiring them for source readiness.
pub(crate) fn usage(
    context: &Context,
    database: &Connection,
    source_id: Option<&str>,
) -> io::Result<Value> {
    let source = match Source::select(&context.cache, source_id, &context.settings) {
        Ok(source) => source,
        Err(_) => return Ok(Value::Null),
    };
    let result = context
        .connect(Some(&source.id), false, false, false)
        .and_then(|connected| connected.call("opencodex/account/rateLimits/read", Value::Null));
    let usage = match result {
        Ok(value) => usage_snapshot(database, &source.id, &value)?,
        Err(_) => Value::Null,
    };
    context.emit(json!({"type": "usage.updated", "sourceId": source.id, "usage": usage}))?;
    Ok(usage)
}

/// Converts quota percentages and durations to the existing renderer's normalized values.
fn usage_snapshot(database: &Connection, source: &str, data: &Value) -> io::Result<Value> {
    let mut limits: Vec<_> = data["rateLimitsByLimitId"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(id, limit)| rate_limit(database, limit, Some(id)))
        .collect();
    if limits.is_empty()
        && let Some(limit) = rate_limit(database, &data["rateLimits"], None)
    {
        limits.push(limit);
    }
    let resets = &data["rateLimitResetCredits"];
    let credits = resets["availableCount"].as_u64().map(|count| {
        let credits: Option<Vec<_>> = resets["credits"].as_array().map(|credits| credits.iter().filter_map(|credit| {
            let id = string(&credit["id"])?;
            let status = credit["status"].as_str()
                .filter(|status| matches!(*status, "available" | "redeeming" | "redeemed"))
                .unwrap_or("unknown");
            Some(json!({"id": id, "status": status, "resetType": string(&credit["resetType"]).unwrap_or("unknown"),
                "title": string(&credit["title"]), "description": string(&credit["description"]),
                "grantedAt": timestamp(database, &credit["grantedAt"]), "expiresAt": timestamp(database, &credit["expiresAt"])}))
        }).collect());
        json!({"availableCount": count, "credits": credits})
    });
    if limits.is_empty() && credits.is_none() {
        return Ok(Value::Null);
    }
    let now: String = database
        .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')", [], |row| {
            row.get(0)
        })
        .map_err(io::Error::other)?;
    Ok(
        json!({"sourceId": source, "limits": limits, "rateLimitResetCredits": credits, "updatedAt": now}),
    )
}

/// Retains separate quota windows and optional balance metadata for one limit.
fn rate_limit(database: &Connection, limit: &Value, fallback: Option<&str>) -> Option<Value> {
    if limit.as_object()?.is_empty() {
        return None;
    }
    let credits = &limit["credits"];
    let credits = credits
        .as_object()
        .filter(|value| !value.is_empty())
        .map(|_| {
            json!({
        "hasCredits": credits["hasCredits"] == true, "unlimited": credits["unlimited"] == true,
        "balance": string(&credits["balance"])})
        });
    Some(
        json!({"limitId": string(&limit["limitId"]).or(fallback), "limitName": string(&limit["limitName"]),
        "planType": string(&limit["planType"]), "primary": rate_window(database, &limit["primary"]),
        "secondary": rate_window(database, &limit["secondary"]), "credits": credits}),
    )
}

/// Labels familiar five-hour and weekly windows while preserving the original duration.
fn rate_window(database: &Connection, window: &Value) -> Option<Value> {
    let used = window["usedPercent"].as_f64()?.clamp(0.0, 100.0);
    let duration = window["windowDurationMins"].as_f64();
    let label = match duration {
        Some(duration) if duration <= 6.0 * 60.0 => "5h",
        Some(duration) if duration >= 6.0 * 24.0 * 60.0 => "weekly",
        _ => "usage",
    };
    Some(
        json!({"label": label, "usedPercent": used, "remainingPercent": 100.0 - used,
        "windowDurationMins": duration, "resetsAt": timestamp(database, &window["resetsAt"])}),
    )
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
