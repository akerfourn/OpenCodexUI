use std::collections::{BTreeMap, HashMap};

use rusqlite::Connection;
use serde_json::{Value, json};

use crate::native_chat_mapping::turn_item;
use crate::native_command_output::CommandOutputTail;
use crate::native_profile::{string, timestamp};

/// Keeps the transcript of each active turn inside the ordered source session.
#[derive(Default)]
pub(crate) struct ActiveTurns {
    sources: HashMap<String, HashMap<String, Turn>>,
}

struct Turn {
    id: String,
    started_at: Value,
    item_ids: Vec<String>,
    items: HashMap<String, Item>,
}

struct Item {
    raw: Value,
    completed: bool,
    text: Option<String>,
    summary_parts: BTreeMap<u64, String>,
    output: Option<CommandOutputTail>,
}

impl ActiveTurns {
    /// Applies source notifications before they are forwarded to a client.
    pub fn observe<'event>(
        &mut self,
        source: &str,
        event: &'event Value,
    ) -> Option<(&'event str, Value)> {
        let payload = &event["payload"];
        let thread = string(&payload["threadId"])?;
        let kind = event["kind"].as_str().unwrap_or_default();
        if kind == "thread.closed" {
            self.remove(source, thread, None);
            return Some((thread, json!({"kind":"closed"})));
        }
        let turn_id = string(&payload["turnId"]).or_else(|| string(&payload["turn"]["id"]))?;
        if kind == "turn.started" {
            let turn = self.start(source, thread, turn_id, &payload["turn"]);
            return Some((thread, json!({"kind":"started","turn":turn})));
        }
        if kind == "turn.completed" {
            let mut turn = self
                .remove(source, thread, Some(turn_id))
                .unwrap_or_else(|| Turn::new(turn_id));
            let completed = turn.complete(thread, &payload["turn"]);
            return Some((thread, json!({"kind":"completed","turn":completed})));
        }
        let turn = self
            .sources
            .get_mut(source)
            .and_then(|turns| turns.get_mut(thread))
            .filter(|turn| turn.id == turn_id)?;
        let change = match kind {
            "item.started" | "item.completed" => {
                let item = turn
                    .record_item(&payload["item"], kind == "item.completed")?
                    .snapshot()?;
                json!({"kind":"item","turnId":turn_id,"item":item})
            }
            "text.delta" => turn.append_delta(payload, "agentMessage")?,
            "reasoning.summaryDelta" => turn.append_delta(payload, "reasoning")?,
            "command.outputDelta" => {
                turn.append_command_output(payload);
                return None;
            }
            _ => return None,
        };
        Some((thread, change))
    }

    /// Copies the turn addressed by the requesting client's source and conversation.
    pub fn snapshot(&self, source: &str, thread: &str) -> Option<Value> {
        self.sources
            .get(source)?
            .get(thread)
            .map(|turn| turn.snapshot(thread))
    }

    /// Resolves a command in the exact active turn without adding its output to the replay log.
    pub fn command(
        &self,
        source: &str,
        thread: &str,
        turn_id: &str,
        item_id: &str,
    ) -> Option<Value> {
        let turn = self.sources.get(source)?.get(thread)?;
        if turn.id != turn_id {
            return None;
        }
        let item = turn.items.get(item_id)?;
        if item.raw["type"] != "commandExecution" {
            return None;
        }
        let mut command = item.raw.clone();
        if let Some(output) = &item.output
            && (!item.completed || string(&command["aggregatedOutput"]).is_none())
        {
            let (text, truncated) = output.view();
            command["aggregatedOutput"] = json!(text);
            command["outputTruncated"] = json!(truncated);
        }
        command["running"] = json!(!item.completed);
        Some(command)
    }

    /// Releases the projection when the owning source session closes.
    pub fn retire(&mut self, source: &str) {
        self.sources.remove(source);
    }

    /// Starts a new projection or enriches the current turn with its initial items.
    fn start(&mut self, source: &str, thread: &str, id: &str, raw: &Value) -> Value {
        let turns = self.sources.entry(source.into()).or_default();
        let turn = turns.entry(thread.into()).or_insert_with(|| Turn::new(id));
        if turn.id != id {
            *turn = Turn::new(id);
        }
        if !raw["startedAt"].is_null() {
            turn.started_at = turn_time(&raw["startedAt"]);
        }
        for item in raw["items"].as_array().into_iter().flatten() {
            turn.record_item(item, false);
        }
        turn.snapshot(thread)
    }

    /// Clears a closed thread or the exact turn named by a terminal event.
    fn remove(&mut self, source: &str, thread: &str, id: Option<&str>) -> Option<Turn> {
        let turns = self.sources.get_mut(source)?;
        let removed = if turns
            .get(thread)
            .is_some_and(|turn| id.is_none_or(|id| turn.id == id))
        {
            turns.remove(thread)
        } else {
            None
        };
        if turns.is_empty() {
            self.sources.remove(source);
        }
        removed
    }
}

impl Turn {
    /// Initializes a turn before any response or reflection summary arrives.
    fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            started_at: Value::Null,
            item_ids: Vec::new(),
            items: HashMap::new(),
        }
    }

    /// Reuses Codex item identities while retaining their transcript order.
    fn item(&mut self, id: &str) -> &mut Item {
        self.items.entry(id.into()).or_insert_with(|| {
            self.item_ids.push(id.into());
            Item {
                raw: json!({"id":id}),
                completed: false,
                text: None,
                summary_parts: BTreeMap::new(),
                output: None,
            }
        })
    }

    /// Updates the output available on demand for a command that the source has started.
    fn append_command_output(&mut self, payload: &Value) {
        let (Some(id), Some(delta)) = (string(&payload["itemId"]), string(&payload["delta"]))
        else {
            return;
        };
        if let Some(item) = self.items.get_mut(id)
            && !item.completed
            && item.raw["type"] == "commandExecution"
        {
            item.output.get_or_insert_default().push(delta);
        }
    }

    /// Reconciles the initial, started and completed forms of the same item.
    fn record_item(&mut self, raw: &Value, completed: bool) -> Option<&Item> {
        let id = string(&raw["id"])?;
        let item = self.item(id);
        if item.completed && !completed {
            return None;
        }
        item.raw = if raw["type"] == "reasoning" {
            json!({"id":id,"type":"reasoning","summary":raw["summary"]})
        } else {
            raw.clone()
        };
        item.completed = completed;
        Some(item)
    }

    /// Accumulates public message text and reflection summaries by item.
    fn append_delta(&mut self, payload: &Value, kind: &str) -> Option<Value> {
        let (Some(id), Some(delta)) = (string(&payload["itemId"]), string(&payload["delta"]))
        else {
            return None;
        };
        let turn_id = self.id.clone();
        let item = self.item(id);
        if item.completed || (!item.raw["type"].is_null() && item.raw["type"] != kind) {
            return None;
        }
        item.raw["type"] = json!(kind);
        if kind == "agentMessage" {
            let appending = item.text.is_some();
            item.text.get_or_insert_default().push_str(delta);
            if payload["phase"].is_string() {
                item.raw["phase"] = payload["phase"].clone();
            }
            if appending {
                return Some(json!({"kind":"text","turnId":turn_id,"itemId":id,
                    "delta":delta,"phase":payload["phase"]}));
            }
        } else {
            let index = payload["summaryIndex"].as_u64()?;
            item.summary_parts.entry(index).or_default().push_str(delta);
        }
        // The first fragment replaces any provisional text in an item-started frame.
        Some(json!({"kind":"item","turnId":turn_id,"item":item.snapshot()?}))
    }

    /// Produces the same transcript items as history, including their live state.
    fn snapshot(&self, thread: &str) -> Value {
        let items: Vec<_> = self
            .item_ids
            .iter()
            .filter_map(|id| self.items.get(id).and_then(Item::snapshot))
            .collect();
        json!({"id":self.id,"threadId":thread,"status":"inProgress",
            "startedAt":self.started_at,"completedAt":null,"durationMs":null,"items":items})
    }

    /// Preserves observed items when a terminal event carries only a summary of the turn.
    fn complete(&mut self, thread: &str, raw: &Value) -> Value {
        for item in raw["items"].as_array().into_iter().flatten() {
            self.record_item(item, true);
        }
        for item in self.items.values_mut() {
            item.completed = true;
        }
        let mut turn = self.snapshot(thread);
        if self.started_at.is_null() {
            turn["startedAt"] = turn_time(&raw["startedAt"]);
        }
        turn["status"] = json!(string(&raw["status"]).unwrap_or("completed"));
        turn["errorMessage"] = raw["error"]["message"].clone();
        turn["completedAt"] = turn_time(&raw["completedAt"]);
        turn["durationMs"] = raw["durationMs"].clone();
        turn
    }
}

impl Item {
    /// Uses streamed content until the source provides the final item.
    fn snapshot(&self) -> Option<Value> {
        let mut raw = self.raw.clone();
        if let Some(text) = &self.text
            && (!self.completed || string(&raw["text"]).is_none())
        {
            raw["text"] = json!(text);
        }
        let has_final_summary = self.completed
            && raw["summary"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| string(part).is_some()));
        if !self.summary_parts.is_empty() && !has_final_summary {
            let mut summaries: BTreeMap<_, _> = raw["summary"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .filter_map(|(index, part)| Some((index as u64, part.as_str()?)))
                .collect();
            summaries.extend(
                self.summary_parts
                    .iter()
                    .map(|(index, part)| (*index, part.as_str())),
            );
            raw["summary"] = json!(summaries.into_values().collect::<Vec<_>>());
        }
        let mut item = turn_item(&raw)?;
        if !self.completed && item["role"] != "user" {
            item["status"] = json!("streaming");
        }
        Some(item)
    }
}

/// Formats source timestamps for the shared turn DTO without opening the profile.
fn turn_time(value: &Value) -> Value {
    if value.is_null() {
        return Value::Null;
    }
    json!(
        Connection::open_in_memory()
            .ok()
            .and_then(|db| timestamp(&db, value))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_active_command_should_collect_output_without_broadcasting_it_in_replay() {
        let mut turns = ActiveTurns::default();
        turns.observe(
            "source",
            &json!({"kind":"turn.started","payload":{
                "threadId":"thread","turn":{"id":"turn","items":[]}
            }}),
        );
        turns.observe("source", &json!({"kind":"item.started","payload":{
            "threadId":"thread","turnId":"turn","item":{"id":"command","type":"commandExecution",
                "command":"fixture","status":"inProgress"}
        }}));

        let event = json!({"kind":"command.outputDelta","payload":{
            "threadId":"thread","turnId":"turn","itemId":"command","delta":"\u{1b}[32mfixture-output"
        }});
        assert!(turns.observe("source", &event).is_none());
        let command = turns
            .command("source", "thread", "turn", "command")
            .unwrap();

        assert_eq!(command["aggregatedOutput"], "fixture-output");
        assert_eq!(command["running"], true);
        assert!(
            turns
                .command("other", "thread", "turn", "command")
                .is_none()
        );
        assert!(
            turns
                .command("source", "thread", "old-turn", "command")
                .is_none()
        );
    }
}
