use codex_rpc::{CallAdaptation, ServerEvent};
use serde_json::{Value, json};

use crate::{source_wire, thread_catalog};

/// Translates the local chat operations while preserving host-supplied execution policy.
pub(crate) fn adapt_call(method: &str, params: Option<&Value>) -> CallAdaptation {
    let native = match method {
        "opencodex/thread/start" => "thread/start",
        "opencodex/thread/resume" => "thread/resume",
        "opencodex/thread/read" => "thread/read",
        "opencodex/thread/loaded/list" => "thread/loaded/list",
        "opencodex/thread/turns/list" => "thread/turns/list",
        "opencodex/thread/items/list" => "thread/items/list",
        "opencodex/thread/fork" => "thread/fork",
        "opencodex/thread/revert" => "thread/revert",
        "opencodex/thread/rollback" => "thread/rollback",
        "opencodex/thread/unsubscribe" => "thread/unsubscribe",
        "opencodex/thread/archive" => "thread/archive",
        "opencodex/thread/unarchive" => "thread/unarchive",
        "opencodex/thread/delete" => "thread/delete",
        "opencodex/thread/compact/start" => "thread/compact/start",
        "opencodex/thread/name/set" => "thread/name/set",
        "opencodex/thread/goal/get" => "thread/goal/get",
        "opencodex/thread/goal/set" => "thread/goal/set",
        "opencodex/thread/goal/clear" => "thread/goal/clear",
        "opencodex/thread/settings/update" => "thread/settings/update",
        "opencodex/thread/backgroundTerminals/list" => "thread/backgroundTerminals/list",
        "opencodex/thread/realtime/start" => "thread/realtime/start",
        "opencodex/thread/realtime/appendAudio" => "thread/realtime/appendAudio",
        "opencodex/turn/start" => "turn/start",
        "opencodex/turn/steer" => "turn/steer",
        "opencodex/turn/interrupt" => "turn/interrupt",
        "opencodex/review/start" => "review/start",
        "opencodex/threads/list" => return thread_catalog::adapt_call(method, params),
        _ => return source_wire::adapt_call(method, params),
    };
    let mut options = match params {
        Some(Value::Object(options)) => options.clone(),
        None => Default::default(),
        _ => {
            return CallAdaptation::Reject(
                json!({ "code": -32602, "message": "Chat params must be an object." }),
            );
        }
    };
    if native == "thread/start" {
        options
            .entry("experimentalRawEvents")
            .or_insert(Value::Bool(false));
    }
    if let Some(directory) = options.remove("workingDirectory") {
        options.insert("cwd".into(), directory);
    }
    if matches!(native, "turn/start" | "turn/steer")
        && let Some(Value::Array(input)) = options.get_mut("input")
    {
        for item in input {
            adapt_input(item);
        }
    }
    CallAdaptation::Translate {
        method: native,
        params: Some(Value::Object(options)),
        map_result: None,
    }
}

/// Translates prepared user input to the Codex thread item types.
fn adapt_input(input: &mut Value) {
    let Some(fields) = input.as_object_mut() else {
        return;
    };
    match fields.get("type").and_then(Value::as_str) {
        Some("imageFile") => {
            fields.insert("type".into(), json!("localImage"));
        }
        Some("text") => {
            if let Some(elements) = fields.remove("textElements") {
                fields.insert("text_elements".into(), elements);
            }
        }
        _ => {}
    }
}

const CHAT_NOTIFICATIONS: &[(&str, &str)] = &[
    ("thread/started", "thread.started"),
    ("thread/closed", "thread.closed"),
    ("thread/status/changed", "thread.statusChanged"),
    ("thread/tokenUsage/updated", "thread.tokenUsageUpdated"),
    ("thread/goal/updated", "thread.goalUpdated"),
    ("thread/goal/cleared", "thread.goalCleared"),
    ("turn/started", "turn.started"),
    ("turn/completed", "turn.completed"),
    ("turn/plan/updated", "turn.planUpdated"),
    ("turn/diff/updated", "turn.diffUpdated"),
    ("item/started", "item.started"),
    ("item/completed", "item.completed"),
    ("item/agentMessage/delta", "text.delta"),
    ("item/reasoning/textDelta", "reasoning.delta"),
    ("item/reasoning/summaryTextDelta", "reasoning.summaryDelta"),
    (
        "item/reasoning/summaryPartAdded",
        "reasoning.summaryPartAdded",
    ),
    ("item/plan/delta", "plan.delta"),
    ("item/commandExecution/outputDelta", "command.outputDelta"),
    ("item/fileChange/outputDelta", "fileChange.outputDelta"),
    ("item/mcpToolCall/progress", "tool.progress"),
    ("rawResponseItem/completed", "rawResponseItem.completed"),
];

/// Recovers the native notification name behind a relay event without altering the wire format.
pub(crate) fn notification_method(kind: &str) -> Option<&'static str> {
    CHAT_NOTIFICATIONS
        .iter()
        .find(|(_, projected)| *projected == kind)
        .map(|(method, _)| *method)
}

/// Projects chat notifications onto the local stream with explicit event kinds.
pub(crate) fn chat_event(event: ServerEvent) -> Option<String> {
    let ServerEvent::Notification { method, params } = event else {
        return None;
    };
    let Some((_, kind)) = CHAT_NOTIFICATIONS
        .iter()
        .find(|(native, _)| *native == method)
    else {
        return source_wire::source_event(&method, params);
    };
    let mut payload = json!({ "kind": kind });
    if let Some(params) = params {
        payload["payload"] = params;
    }
    Some(format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0", "method": "opencodex/chat/event", "params": payload
        })
    ))
}
