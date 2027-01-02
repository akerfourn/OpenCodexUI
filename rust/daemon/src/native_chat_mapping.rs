use rusqlite::Connection;
use serde_json::{Value, json};

use crate::native_chat_input::file_reference;
use crate::native_profile::{path_name, string, timestamp};
use crate::thread_catalog::thread_summary;

/// Adds UI fields to the engine-independent thread DTO shared with headless sessions.
pub(crate) fn thread(
    database: &Connection,
    raw: &Value,
    source_id: &str,
    model: &Value,
    effort: &Value,
    archived: bool,
    from_catalog: bool,
) -> Value {
    let mut thread = if from_catalog {
        raw.clone()
    } else {
        thread_summary(raw)
    };
    let updated = thread
        .as_object_mut()
        .and_then(|fields| fields.remove("updatedAtUnixSeconds"));
    let title = thread["codexTitle"].as_str().unwrap_or_default().trim();
    thread["title"] = if title.is_empty() {
        thread["preview"].clone()
    } else {
        json!(title)
    };
    thread["projectName"] = json!(thread["projectPath"].as_str().and_then(path_name));
    thread["updatedAt"] = json!(
        updated
            .as_ref()
            .and_then(|value| timestamp(database, value))
    );
    thread["sourceId"] = json!(source_id);
    thread["isArchived"] = json!(archived);
    thread["model"] = json!(model.as_str());
    thread["reasoningEffort"] = json!(effort.as_str());
    thread["customTitle"] = Value::Null;
    if thread["status"].is_null() {
        thread.as_object_mut().unwrap().remove("status");
    }
    thread
}

/// Maps persisted or engine-reported turn history to the desktop transcript.
pub(crate) fn turns(database: &Connection, thread_id: &str, values: &[Value]) -> Vec<Value> {
    values.iter().filter_map(|turn| {
        let id = string(&turn["id"])?;
        let items: Vec<_> = turn["items"].as_array().into_iter().flatten().filter_map(turn_item).collect();
        let mut mapped = json!({"id": id, "threadId": thread_id, "status": turn["status"],
            "errorMessage": turn["error"]["message"], "startedAt": timestamp(database, &turn["startedAt"]),
            "completedAt": timestamp(database, &turn["completedAt"]), "durationMs": turn["durationMs"], "items": items});
        if let Some(context) = turn.get("openCodexUiWorkspace").filter(|value| value.is_object()) {
            mapped["workspaceContext"] = context.clone();
        }
        Some(mapped)
    }).collect()
}

/// Translates the relay's source events without accepting identity from the renderer.
pub(crate) fn events(source_id: &str, event: &Value) -> Vec<Value> {
    let payload = &event["payload"];
    if event["kind"] == "thread.started" {
        let thread = thread_summary(&payload["thread"]);
        if string(&thread["id"]).is_some() && string(&thread["parentThreadId"]).is_some() {
            return vec![
                json!({"type":"native.thread.discover","sourceId":source_id,"thread":thread}),
            ];
        }
        return Vec::new();
    }
    let Some(thread) = string(&payload["threadId"]) else {
        return Vec::new();
    };
    match event["kind"].as_str() {
        Some("thread.goalUpdated") => {
            return crate::native_thread_goals::map(&payload["goal"], thread).map(|goal| {
                json!({"type":"thread.goal.updated","sourceId":source_id,"threadId":thread,"goal":goal})
            }).into_iter().collect();
        }
        Some("thread.goalCleared") => {
            return vec![
                json!({"type":"thread.goal.cleared","sourceId":source_id,"threadId":thread}),
            ];
        }
        _ => {}
    }
    let turn = string(&payload["turnId"]).or_else(|| string(&payload["turn"]["id"]));
    let Some(turn) = turn else {
        return Vec::new();
    };
    let value = match event["kind"].as_str() {
        Some("turn.started") => {
            json!({"type": "turn.started", "sourceId": source_id, "threadId": thread, "turnId": turn})
        }
        Some("turn.completed") => {
            let mut completed = json!({"type": "turn.completed", "sourceId": source_id, "threadId": thread,
                "turnId": turn, "durationMs": payload["turn"]["durationMs"]});
            if let Some(status) = payload["turn"]["status"].as_str() {
                completed["turnStatus"] = json!(status);
            }
            if let Some(error) = payload["turn"]["error"]["message"].as_str() {
                completed["errorMessage"] = json!(error);
            }
            completed
        }
        Some("text.delta") if payload["itemId"].is_string() && payload["delta"].is_string() => {
            json!({"type": "message.delta", "sourceId": source_id, "threadId": thread,
                "messageId": payload["itemId"], "turnId": turn, "delta": payload["delta"]})
        }
        Some("item.started" | "item.completed") => {
            let Some(item) = turn_item(&payload["item"]) else {
                return Vec::new();
            };
            let complete = event["kind"] == "item.completed";
            let mut live = vec![];
            if item["role"] == "assistant" {
                if complete {
                    live.push(json!({"type": "message.completed", "sourceId": source_id,
                        "threadId": thread, "messageId": item["id"]}));
                } else {
                    let mut message = item;
                    message["threadId"] = json!(thread);
                    message["turnId"] = json!(turn);
                    message["status"] = json!("streaming");
                    live.push(json!({"type": "message.started", "sourceId": source_id, "threadId": thread, "message": message}));
                }
            } else if item["role"] == "activity" {
                let activity = json!({"id": item["id"], "threadId": thread, "kind": item["kind"], "title": turn,
                    "summary": item["summary"], "content": item["content"], "details": item["details"],
                    "status": if complete { "completed" } else { "running" }});
                live.push(json!({"type": "activity.updated", "sourceId": source_id, "threadId": thread, "activity": activity}));
            }
            return live;
        }
        _ => return Vec::new(),
    };
    vec![value]
}

/// Normalizes user, assistant, and tool items while preserving source content.
pub(crate) fn turn_item(item: &Value) -> Option<Value> {
    let id = string(&item["id"])?;
    let kind = string(&item["type"])?;
    if kind == "userMessage" {
        let content = item["content"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let (text, attachments) = user_content(content, id);
        let mut mapped = json!({"id": id, "role": "user", "content": text, "status": "completed",
            "createdAt": null, "attachments": attachments});
        if item["kind"] == "steer" {
            mapped["kind"] = json!("steer");
        }
        return Some(mapped);
    }
    if kind == "agentMessage" {
        return Some(
            json!({"id": id, "role": "assistant", "content": item["text"].as_str().unwrap_or_default(),
            "status": "completed", "createdAt": null, "phase": item["phase"].as_str()}),
        );
    }
    if kind == "fileChange" {
        return Some(file_change(item, id));
    }
    let summary = item["text"]
        .as_str()
        .or(item["review"].as_str())
        .or(item["command"].as_str())
        .or(item["tool"].as_str())
        .or(item["query"].as_str())
        .unwrap_or_default();
    let summary = if kind == "reasoning" {
        item["summary"]
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        summary.to_owned()
    };
    if kind == "reasoning" && summary.is_empty() {
        return None;
    }
    Some(
        json!({"id": id, "role": "activity", "kind": kind, "content": summary, "summary": summary,
        "details": item["aggregatedOutput"].as_str(), "status": "completed", "createdAt": null}),
    )
}

/// Keeps file names and diff data for the desktop's file-change activity row.
fn file_change(item: &Value, id: &str) -> Value {
    let changes: Vec<_> = item["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|change| {
            let path = string(&change["path"])?;
            let kind = change["kind"]["type"].as_str().unwrap_or("update");
            let diff = change["diff"].as_str().unwrap_or_default();
            Some(json!({"path":path,"kind":kind,"diff":diff}))
        })
        .collect();
    let label = changes
        .iter()
        .filter_map(|change| change["path"].as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let details = if changes
        .iter()
        .any(|change| string(&change["diff"]).is_some())
    {
        Some(json!({"changes":changes}).to_string())
    } else {
        item["aggregatedOutput"].as_str().map(str::to_owned)
    };
    json!({"id":id,"role":"activity","kind":"fileChange","content":label,"summary":label,
        "status":"completed","createdAt":null,"details":details})
}

/// Recovers file markers as attachments while retaining ordinary and malformed text.
fn user_content(content: &[Value], item_id: &str) -> (String, Vec<Value>) {
    let mut text = Vec::new();
    let mut attachments = Vec::new();
    for (index, entry) in content.iter().enumerate() {
        let id = format!("{item_id}:{index}");
        if entry["type"] == "text" {
            if let Some(value) = entry["text"].as_str() {
                if let Some(file) = file_reference(value, &id) {
                    attachments.push(file);
                } else {
                    text.push(value);
                }
            }
            continue;
        }
        let image = match entry["type"].as_str() {
            Some("image") => string(&entry["url"]).map(|url| ("dataUrl", url)),
            Some("localImage") => string(&entry["path"]).map(|path| ("localPath", path)),
            _ => None,
        };
        if let Some((source, value)) = image {
            attachments.push(json!({"id":id,"kind":"image","source":source,"value":value}));
        }
    }
    (text.join("\n\n"), attachments)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_user_item_should_preserve_a_cached_steer_marker() {
        let cached = json!({
            "id": "steer-1000-a", "type": "userMessage", "kind": "steer",
            "content": [{"type": "text", "text": "Continue"}]
        });

        let mapped = turn_item(&cached).expect("cached steer should be mapped as a user item");

        assert_eq!(mapped["kind"], "steer");
    }

    #[test]
    fn test_file_change_should_supply_names_and_visual_diff_details() {
        let diff = "@@ -1 +1 @@\n-avant\n+après";
        let raw = json!({
            "id": "change", "type": "fileChange", "changes": [
                {"path":"src/main.rs","kind":{"type":"update"},"diff":diff},
                {"path":"README.md","kind":{"type":"add"},"diff":"+Exemple"}
            ]
        });

        let item = turn_item(&raw).expect("mapped file change");
        let details: Value = serde_json::from_str(item["details"].as_str().unwrap()).unwrap();

        assert_eq!(item["content"], "src/main.rs, README.md");
        assert_eq!(
            details["changes"][0],
            json!({"path":"src/main.rs","kind":"update","diff":diff})
        );
        assert_eq!(details["changes"][1]["kind"], "add");
    }
}
