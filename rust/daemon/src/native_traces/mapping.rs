use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::native_profile::string;

/// Identifies a trace without retaining the Codex notification or renderer payload.
pub(super) struct Target<'a> {
    pub source: Option<&'a str>,
    pub thread: &'a str,
    pub turn: Option<&'a str>,
    pub item: Option<&'a str>,
    pub details: Map<String, Value>,
}

/// Recovers a source notification after local relay adaptation.
pub(super) fn notification(frame: &Value) -> Option<(&str, &Value)> {
    let wire = frame["method"].as_str()?;
    let params = &frame["params"];
    match wire {
        "opencodex/chat/event" => Some((
            crate::chat_wire::notification_method(params["kind"].as_str()?)?,
            &params["payload"],
        )),
        "opencodex/source/event" if params["kind"] == "command.output" => {
            Some(("command/exec/outputDelta", &params["payload"]))
        }
        "opencodex/source/event" if params["kind"] == "process.output" => {
            Some(("process/outputDelta", &params["payload"]))
        }
        method if frame["id"].is_null() && !method.starts_with("opencodex/") => {
            Some((method, params))
        }
        _ => None,
    }
}

/// Whitelists metadata fields from native notifications.
pub(super) fn raw<'a>(source: &'a str, method: &str, params: &'a Value) -> Option<Target<'a>> {
    let thread = string(&params["threadId"])?;
    let turn = &params["turn"];
    let item = &params["item"];
    let item_type = item["type"].as_str();
    let mut details = Map::new();
    if let Some(fields) = params.as_object() {
        let keys = fields
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        details.insert("parameterKeys".into(), json!(keys));
    }
    text(&mut details, "itemType", &item["type"]);
    text(&mut details, "itemStatus", &item["status"]);
    match item_type {
        Some("collabAgentToolCall") => {
            text(&mut details, "collaborationTool", &item["tool"]);
            count(&mut details, "receiverCount", &item["receiverThreadIds"]);
        }
        Some("subAgentActivity") => {
            text(&mut details, "collaborationActivity", &item["kind"]);
            details.insert(
                "hasAgentThreadId".into(),
                json!(string(&item["agentThreadId"]).is_some()),
            );
        }
        Some("function_call") => {
            text(&mut details, "functionNamespace", &item["namespace"]);
            text(&mut details, "functionName", &item["name"]);
            details.insert(
                "hasArguments".into(),
                json!(string(&item["arguments"]).is_some()),
            );
        }
        Some("agent_message") => {
            details.insert("hasAuthor".into(), json!(string(&item["author"]).is_some()));
            details.insert(
                "hasRecipient".into(),
                json!(string(&item["recipient"]).is_some()),
            );
        }
        _ => {}
    }
    match method {
        "turn/started" | "turn/completed" => {
            text(&mut details, "turnStatus", &turn["status"]);
            text(&mut details, "itemsView", &turn["itemsView"]);
            count(&mut details, "turnItemCount", &turn["items"]);
            for key in ["durationMs", "completedAt"] {
                if turn[key].is_number() {
                    details.insert(key.into(), turn[key].clone());
                }
            }
            error_details(&mut details, &turn["error"]);
        }
        "thread/status/changed" => {
            let status = &params["status"];
            text(&mut details, "status", &status["type"]);
            let flags = status["activeFlags"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(string)
                .collect::<Vec<_>>()
                .join(", ");
            if !flags.is_empty() {
                details.insert("activeFlags".into(), json!(flags));
            }
        }
        "turn/plan/updated" => count(&mut details, "planStepCount", &params["plan"]),
        "turn/diff/updated" => {
            details.insert("diffLength".into(), json!(length(&params["diff"])));
        }
        "error" => {
            if params["willRetry"] == true {
                details.insert("willRetry".into(), Value::Bool(true));
            }
            error_details(&mut details, &params["error"]);
        }
        "model/rerouted" => {
            for key in ["fromModel", "toModel", "reason"] {
                text(&mut details, key, &params[key]);
            }
        }
        "model/verification" => count(&mut details, "verificationCount", &params["verifications"]),
        "model/safetyBuffering/updated" => {
            text(&mut details, "model", &params["model"]);
            text(&mut details, "fasterModel", &params["fasterModel"]);
            if params["showBufferingUi"] == true {
                details.insert("showBufferingUi".into(), Value::Bool(true));
            }
            count(&mut details, "reasonCount", &params["reasons"]);
        }
        "hook/started" | "hook/completed" => {
            let run = &params["run"];
            text(&mut details, "hookId", &run["id"]);
            text(&mut details, "hookEvent", &run["eventName"]);
            text(&mut details, "hookStatus", &run["status"]);
        }
        method
            if method.ends_with("Delta")
                || method.ends_with("/delta")
                || method == "item/fileChange/patchUpdated" =>
        {
            details.insert("deltaLength".into(), json!(length(&params["delta"])));
            text(&mut details, "phase", &params["phase"]);
        }
        _ => {}
    }
    Some(Target {
        source: Some(source),
        thread,
        turn: string(&params["turnId"]).or_else(|| string(&turn["id"])),
        item: string(&params["itemId"]).or_else(|| string(&item["id"])),
        details,
    })
}

/// Projects renderer notices to bounded routing metadata.
pub(super) fn backend(event: &Value) -> Option<Target<'_>> {
    let name = string(&event["type"])?;
    let thread = &event["thread"];
    let message = &event["message"];
    let activity = &event["activity"];
    let approval = &event["approval"];
    let collaboration = &event["event"];
    let usage = &event["usage"];
    let mut target = Target {
        source: string(&event["sourceId"]),
        thread: event["threadId"].as_str().unwrap_or_default(),
        turn: None,
        item: None,
        details: Map::new(),
    };
    let details = match name {
        "thread.opened" | "thread.created" | "thread.discovered" | "thread.metadata.updated" => {
            target.source = string(&thread["sourceId"]);
            target.thread = string(&thread["id"])?;
            if matches!(name, "thread.opened" | "thread.created") {
                json!({"turnCount":event["turns"].as_array().map_or(0,Vec::len)})
            } else {
                json!({})
            }
        }
        "collaboration.updated" => {
            target.thread = string(&collaboration["threadId"])?;
            target.turn = string(&collaboration["turnId"]);
            target.item = string(&collaboration["callId"]);
            json!({"action":collaboration["action"],"status":collaboration["status"],
                "receiverCount":collaboration["receiverThreadIds"].as_array().map_or(0,Vec::len)})
        }
        "thread.turns.prepended" | "thread.turns.synced" => {
            json!({"turnCount":event["turns"].as_array().map_or(0,Vec::len),"hasMoreOlderMessages":event["hasMoreOlderMessages"]})
        }
        "thread.sync.started"
        | "thread.sync.completed"
        | "thread.recovery.started"
        | "thread.recovery.completed"
        | "thread.renamed"
        | "thread.deleted"
        | "thread.goal.cleared" => json!({}),
        "thread.goal.updated" => {
            json!({"status":event["goal"]["status"],"tokenBudget":event["goal"]["tokenBudget"],
            "tokensUsed":event["goal"]["tokensUsed"]})
        }
        "thread.tokenUsage.updated" => {
            target.thread = string(&usage["threadId"])?;
            target.turn = string(&usage["turnId"]);
            json!({"totalTokens":usage["total"]["totalTokens"],"usedPercent":usage["usedPercent"]})
        }
        "message.started" => {
            target.turn = string(&message["turnId"]);
            target.item = string(&message["id"]);
            json!({"phase":message["phase"]})
        }
        "message.delta" => {
            target.turn = string(&event["turnId"]);
            target.item = string(&event["messageId"]);
            json!({"deltaLength":length(&event["delta"]),"phase":event["phase"]})
        }
        "message.completed" => {
            target.item = string(&event["messageId"]);
            json!({})
        }
        "activity.started" | "activity.updated" => {
            target.item = string(&activity["id"]);
            json!({"activityKind":activity["kind"],"activityStatus":activity["status"]})
        }
        "activity.completed" => {
            target.item = string(&event["activityId"]);
            json!({})
        }
        "turn.started" | "turn.completed" => {
            target.turn = string(&event["turnId"]);
            if name == "turn.completed" {
                json!({"durationMs":event["durationMs"]})
            } else {
                json!({})
            }
        }
        "approval.requested" => {
            target.thread = string(&approval["threadId"])?;
            target.source = string(&approval["sourceId"]);
            json!({"approvalKind":approval["kind"]})
        }
        "error" => json!({"recoverable":event["recoverable"].as_bool().unwrap_or(false)}),
        _ => return None,
    };
    if target.thread.is_empty() {
        return None;
    }
    target.details = details.as_object()?.clone();
    Some(target)
}

/// Counts UTF-16 code units to match the renderer's text metrics.
pub(super) fn length(value: &Value) -> usize {
    value.as_str().unwrap_or_default().encode_utf16().count()
}

/// Returns the same short content digest as the legacy diagnostic UI.
pub(super) fn hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))[..16].to_owned()
}

/// Normalizes and bounds text allowed in diagnostic metadata.
pub(super) fn truncate(value: &str, limit: usize) -> String {
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if value.chars().count() > limit {
        value.chars().take(limit - 3).collect::<String>() + "..."
    } else {
        value
    }
}

/// Includes only the abbreviated error text and its scalar code.
fn error_details(details: &mut Map<String, Value>, error: &Value) {
    if let Some(message) = string(&error["message"]) {
        details.insert("errorMessage".into(), json!(truncate(message, 240)));
    }
    text(details, "errorCode", &error["codexErrorInfo"]["code"]);
}

/// Adds nonempty textual metadata without an arbitrary object or array value.
fn text(details: &mut Map<String, Value>, name: &str, value: &Value) {
    if let Some(text) = string(value) {
        details.insert(name.into(), json!(text));
    }
}

/// Adds an array's cardinality in place of its contents.
fn count(details: &mut Map<String, Value>, name: &str, value: &Value) {
    if let Some(values) = value.as_array() {
        details.insert(name.into(), json!(values.len()));
    }
}
