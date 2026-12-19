use std::io;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_chat::{native_status, read_thread};
use crate::native_profile::string;
use crate::native_runtime::{Connected, Context, required};
use crate::native_workspace;
use crate::native_worktree_activity::source_guard;
use crate::native_worktree_permissions::WorktreePolicy;

/// Handles native goals on the engine that owns the thread.
pub(crate) fn execute(
    context: &Context,
    database: &Connection,
    source: &Connected<'_>,
    cached: Option<&Value>,
    request: &Value,
    method: &str,
) -> io::Result<Value> {
    let id = required(request, "threadId")?;
    let _guard = if method == "threads.goal.read" {
        None
    } else {
        let guard = source_guard(context, &source.source_id, false)?;
        source.verify_current(database)?;
        Some(guard)
    };
    match method {
        "threads.goal.read" => {
            crate::native_traces::goal(
                context,
                &source.source_id,
                id,
                "thread.goal.get",
                &Value::Null,
            );
            let result = source.call("opencodex/thread/goal/get", json!({"threadId":id}))?;
            Ok(map(&result["goal"], id).unwrap_or(Value::Null))
        }
        "threads.goal.clear" => {
            crate::native_traces::goal(
                context,
                &source.source_id,
                id,
                "thread.goal.clear",
                &Value::Null,
            );
            let result = source.call("opencodex/thread/goal/clear", json!({"threadId":id}))?;
            let cleared = result["cleared"]
                .as_bool()
                .ok_or_else(|| invalid("Codex did not confirm the goal clear request."))?;
            Ok(json!({"cleared":cleared}))
        }
        "threads.goal.set" => {
            let params = patch(request, id)?;
            if params["status"] == "active" {
                resume(database, source, cached, id)?;
            }
            crate::native_traces::goal(context, &source.source_id, id, "thread.goal.set", &params);
            let result = source.call("opencodex/thread/goal/set", params)?;
            map(&result["goal"], id)
                .ok_or_else(|| invalid("Codex returned an invalid native goal."))
        }
        _ => unreachable!("checked goal route"),
    }
}

/// Preserves omitted fields and explicit nulls in the app-server request.
fn patch(request: &Value, id: &str) -> io::Result<Value> {
    let mut result = json!({"threadId":id});
    for field in ["objective", "status", "tokenBudget"] {
        let Some(value) = request.get(field) else {
            continue;
        };
        let valid = value.is_null()
            || match field {
                "objective" => value.is_string(),
                "status" => status(value).is_some(),
                "tokenBudget" => value.as_i64().is_some(),
                _ => unreachable!("checked goal field"),
            };
        if !valid {
            return Err(invalid("Invalid native goal edit."));
        }
        result[field] = value.clone();
    }
    Ok(result)
}

/// Resumes an active goal's thread only after checking its persisted execution context.
fn resume(
    database: &Connection,
    source: &Connected<'_>,
    cached: Option<&Value>,
    id: &str,
) -> io::Result<()> {
    let workspace_id = database
        .query_row(
            "SELECT current_workspace_id FROM threads WHERE id=?1 AND source_id=?2",
            params![id, source.source_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(io::Error::other)?
        .flatten();
    let workspace = workspace_id
        .as_deref()
        .map(|workspace| {
            native_workspace::execution(
                database,
                &source.source_id,
                None,
                Some(workspace),
                Some(id),
            )
        })
        .transpose()?;
    let response = read_thread(source, id)?;
    let thread = &response["thread"];
    let path = workspace
        .as_ref()
        .map(|workspace| workspace.path.as_str())
        .or_else(|| cached.and_then(|thread| string(&thread["projectPath"])));
    if thread["id"] != id || path.is_some_and(|path| thread["cwd"] != path) {
        return Err(invalid("The goal's conversation or its workspace changed."));
    }
    if native_status(thread) == "active" {
        return Ok(());
    }
    let policy = workspace
        .as_ref()
        .map(|workspace| WorktreePolicy::prepare(source, workspace, false))
        .transpose()?
        .flatten();
    let mut params = json!({"threadId":id,"excludeTurns":true});
    if let Some(path) = path {
        params["workingDirectory"] = json!(path);
    }
    if let Some(policy) = &policy {
        policy.apply(&mut params, path.expect("worktree policy has a path"));
    }
    let resumed = source.call("opencodex/thread/resume", params)?;
    if resumed["thread"]["id"] != id || path.is_some_and(|path| resumed["thread"]["cwd"] != path) {
        return Err(invalid(
            "Codex did not resume the goal's conversation in its workspace.",
        ));
    }
    if let Some(policy) = policy {
        policy.verify(&resumed, path.expect("worktree policy has a path"), None)?;
    }
    Ok(())
}

/// Projects the same DTO in both responses and source notifications.
pub(crate) fn map(goal: &Value, thread: &str) -> Option<Value> {
    let status = status(&goal["status"])?;
    if thread.is_empty() || string(&goal["threadId"]).is_some_and(|id| id != thread) {
        return None;
    }
    Some(json!({
        "threadId":thread,"objective":goal["objective"].as_str().unwrap_or_default(),"status":status,
        "tokenBudget":number(&goal["tokenBudget"]),"tokensUsed":number(&goal["tokensUsed"]).unwrap_or_else(|| json!(0)),
        "timeUsedSeconds":number(&goal["timeUsedSeconds"]).unwrap_or_else(|| json!(0)),
        "createdAt":number(&goal["createdAt"]).unwrap_or_else(|| json!(0)),
        "updatedAt":number(&goal["updatedAt"]).unwrap_or_else(|| json!(0))
    }))
}

/// Accepts only known source statuses for goal edits and events.
fn status(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| {
        matches!(
            *value,
            "active" | "paused" | "blocked" | "usageLimited" | "budgetLimited" | "complete"
        )
    })
}

/// Keeps the source's JSON number encoding and ignores malformed counters.
fn number(value: &Value) -> Option<Value> {
    value.is_number().then(|| value.clone())
}
