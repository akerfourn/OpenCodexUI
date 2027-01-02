use serde_json::{Value, json};

/// Returns the historical page with the active state tied to its replay position.
pub(super) fn open(page: &Value, active: &Value) -> Value {
    json!({"kind":"snapshot","history":history(page),"snapshot":{
        "turn":turn(&active["turn"]),
        "recentCompletedTurn":turn(&active["recentCompletedTurn"]),
        "position":active["position"],
        "pendingApprovals":active["pendingApprovals"].as_array().into_iter().flatten()
            .filter_map(|approval| approval["id"].as_str()).collect::<Vec<_>>()
    }})
}

/// Applies the same view to every historical page and the current live turn.
pub(super) fn history(page: &Value) -> Value {
    let turns = page["turns"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(turn)
        .collect::<Vec<_>>();
    json!({"turns":turns,"nextCursor":page["nextCursor"]})
}

/// Preserves replay alignment even when a local event has no remote representation.
pub(super) fn follow(reply: &Value) -> Value {
    if reply["kind"] == "snapshot" {
        return open(&reply["history"], &reply["snapshot"]);
    }
    let events: Vec<_> = reply["events"]
        .as_array()
        .into_iter()
        .flatten()
        .map(event)
        .collect();
    json!({"kind":"replay","events":events})
}

/// Adds activity updates beside the original revision so older readers can skip them.
fn event(event: &Value) -> Value {
    let local = &event["change"];
    let mut projected = json!({"position":event["position"],"change":change(local)});
    if local["kind"] == "item"
        && let Some(item) = activity_item(&local["item"])
    {
        projected["activity"] = json!({"turnId":local["turnId"],"item":item});
    }
    projected
}

/// Retains the public phase on streaming fragments as well as complete items.
fn change(change: &Value) -> Option<Value> {
    let kind = change["kind"].as_str()?;
    let value = match kind {
        "started" | "completed" => json!({"kind":kind,"turn":turn(&change["turn"])?}),
        "item" => {
            json!({"kind":kind,"turnId":change["turnId"],"item":message_item(&change["item"])?})
        }
        "text" => json!({"kind":kind,"turnId":change["turnId"],"itemId":change["itemId"],
            "delta":change["delta"],"phase":phase(&change["phase"])}),
        "approval" => json!({"kind":kind,"approvalId":change["approval"]["id"].as_str()?}),
        "approvalResolved" => json!({"kind":kind,"approvalId":change["approvalId"].as_str()?}),
        "closed" => json!({"kind":kind}),
        _ => return None,
    };
    Some(value)
}

/// Anchors each activity before the next message in the original text-only projection.
fn turn(turn: &Value) -> Option<Value> {
    let id = turn["id"].as_str()?;
    let mut items = Vec::new();
    let mut activities = Vec::new();
    for item in turn["items"].as_array().into_iter().flatten() {
        if let Some(message) = message_item(item) {
            items.push(message);
        } else if let Some(activity) = activity_item(item) {
            activities.push(json!({"before":items.len(),"item":activity}));
        }
    }
    Some(
        json!({"id":id,"status":turn["status"],"startedAt":turn["startedAt"].as_str(),
        "durationMs":turn["durationMs"].as_u64(),"items":items,"activities":activities}),
    )
}

/// Exposes messages and the published reasoning summary, never the source reasoning payload.
fn message_item(item: &Value) -> Option<Value> {
    let role = match item["role"].as_str()? {
        role @ ("user" | "assistant") => role,
        "activity" if item["kind"] == "reasoning" => "reasoning",
        _ => return None,
    };
    let mut message = json!({"id":item["id"].as_str()?,"role":role,
        "content":item["content"].as_str()?});
    if role == "assistant"
        && let Some(phase) = phase(&item["phase"])
    {
        message["phase"] = json!(phase);
    }
    if role == "user" && item["kind"] == "steer" {
        message["kind"] = json!("steer");
    }
    Some(message)
}

/// Shares activity categories and visible plan text without local paths, commands or tool payloads.
fn activity_item(item: &Value) -> Option<Value> {
    if item["role"] != "activity" || item["kind"] == "reasoning" {
        return None;
    }
    let kind = match item["kind"].as_str()? {
        kind @ ("plan"
        | "commandExecution"
        | "fileChange"
        | "mcpToolCall"
        | "dynamicToolCall"
        | "webSearch"
        | "imageView"
        | "imageGeneration"
        | "collabAgentToolCall"
        | "subAgentActivity"
        | "enteredReviewMode"
        | "exitedReviewMode"
        | "contextCompaction"
        | "hookPrompt") => kind,
        _ => "activity",
    };
    let content = if kind == "plan" {
        item["content"].as_str().unwrap_or_default()
    } else {
        ""
    };
    Some(
        json!({"id":item["id"].as_str()?,"role":"activity","kind":kind,
        "content":content,"running":item["status"] == "streaming"}),
    )
}

/// Accepts only the two source message phases understood by the chat views.
fn phase(value: &Value) -> Option<&str> {
    match value.as_str()? {
        phase @ ("commentary" | "final_answer") => Some(phase),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_history_should_keep_message_phases_and_steers_without_forwarding_file_details() {
        let page = json!({"turns":[{
            "id":"turn","status":"completed","startedAt":"2027-01-02T10:00:00Z","durationMs":12000,
            "items":[
                {"id":"comment","role":"assistant","phase":"commentary","content":"Je vérifie."},
                {"id":"change","role":"activity","kind":"fileChange","content":"fixture-path",
                    "details":"fixture-diff","status":"completed"},
                {"id":"steer","role":"user","kind":"steer","content":"Précision"},
                {"id":"answer","role":"assistant","phase":"final_answer","content":"Résultat"}
            ]
        }]});

        let projection = history(&page);
        let turn = &projection["turns"][0];
        assert_eq!(turn["durationMs"], 12000);
        assert_eq!(turn["items"][0]["phase"], "commentary");
        assert_eq!(turn["items"][1]["kind"], "steer");
        assert_eq!(turn["items"][2]["phase"], "final_answer");
        assert_eq!(
            turn["activities"],
            json!([{"before":1,"item":{"id":"change","role":"activity","kind":"fileChange","content":"","running":false}}])
        );
        assert!(!projection.to_string().contains("fixture-path"));
        assert!(!projection.to_string().contains("fixture-diff"));
    }

    #[test]
    fn test_replay_should_add_activity_at_the_same_revision_and_omit_private_output() {
        let replay = json!({"kind":"replay","events":[
            {"position":{"streamId":"s","revision":4},"change":{"kind":"item","turnId":"turn",
                "item":{"id":"command","role":"activity","kind":"commandExecution",
                    "content":"fixture-command","details":"fixture-output","status":"streaming"}}},
            {"position":{"streamId":"s","revision":5},"change":{"kind":"text","turnId":"turn",
                "itemId":"answer","delta":"suite","phase":"final_answer"}}
        ]});

        let projection = follow(&replay);
        let activity = &projection["events"][0];
        assert_eq!(activity["position"]["revision"], 4);
        assert_eq!(activity["change"], Value::Null);
        assert_eq!(activity["activity"]["item"]["kind"], "commandExecution");
        assert_eq!(activity["activity"]["item"]["running"], true);
        assert_eq!(projection["events"][1]["change"]["phase"], "final_answer");
        assert!(!projection.to_string().contains("fixture-command"));
        assert!(!projection.to_string().contains("fixture-output"));
    }
}
