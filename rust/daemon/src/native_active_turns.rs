use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use crate::native_chat_mapping::turn_item;
use crate::native_profile::string;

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
}

impl ActiveTurns {
    /// Applies source notifications before they are forwarded to a client.
    pub fn observe(&mut self, source: &str, event: &Value) {
        let payload = &event["payload"];
        let Some(thread) = string(&payload["threadId"]) else {
            return;
        };
        let kind = event["kind"].as_str().unwrap_or_default();
        if kind == "thread.closed" {
            self.remove(source, thread, None);
            return;
        }
        let Some(turn_id) = string(&payload["turnId"]).or_else(|| string(&payload["turn"]["id"]))
        else {
            return;
        };
        if kind == "turn.started" {
            self.start(source, thread, turn_id, &payload["turn"]);
            return;
        }
        if kind == "turn.completed" {
            self.remove(source, thread, Some(turn_id));
            return;
        }
        let Some(turn) = self
            .sources
            .get_mut(source)
            .and_then(|turns| turns.get_mut(thread))
            .filter(|turn| turn.id == turn_id)
        else {
            return;
        };
        match kind {
            "item.started" | "item.completed" => {
                turn.record_item(&payload["item"], kind == "item.completed")
            }
            "text.delta" => turn.append_delta(payload, "agentMessage"),
            "reasoning.summaryDelta" => turn.append_delta(payload, "reasoning"),
            _ => {}
        }
    }

    /// Copies the turn addressed by the requesting client's source and conversation.
    pub fn snapshot(&self, source: &str, thread: &str) -> Option<Value> {
        self.sources
            .get(source)?
            .get(thread)
            .map(|turn| turn.snapshot(thread))
    }

    /// Releases the projection when the owning source session closes.
    pub fn retire(&mut self, source: &str) {
        self.sources.remove(source);
    }

    /// Starts a new projection or enriches the current turn with its initial items.
    fn start(&mut self, source: &str, thread: &str, id: &str, raw: &Value) {
        let turns = self.sources.entry(source.into()).or_default();
        let turn = turns.entry(thread.into()).or_insert_with(|| Turn::new(id));
        if turn.id != id {
            *turn = Turn::new(id);
        }
        if !raw["startedAt"].is_null() {
            turn.started_at = raw["startedAt"].clone();
        }
        for item in raw["items"].as_array().into_iter().flatten() {
            turn.record_item(item, false);
        }
    }

    /// Clears a closed thread or the exact turn named by a terminal event.
    fn remove(&mut self, source: &str, thread: &str, id: Option<&str>) {
        let Some(turns) = self.sources.get_mut(source) else {
            return;
        };
        if turns
            .get(thread)
            .is_some_and(|turn| id.is_none_or(|id| turn.id == id))
        {
            turns.remove(thread);
        }
        if turns.is_empty() {
            self.sources.remove(source);
        }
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
            }
        })
    }

    /// Reconciles the initial, started and completed forms of the same item.
    fn record_item(&mut self, raw: &Value, completed: bool) {
        let Some(id) = string(&raw["id"]) else {
            return;
        };
        let item = self.item(id);
        if item.completed && !completed {
            return;
        }
        item.raw = if raw["type"] == "reasoning" {
            json!({"id":id,"type":"reasoning","summary":raw["summary"]})
        } else {
            raw.clone()
        };
        item.completed = completed;
    }

    /// Accumulates public message text and reflection summaries by item.
    fn append_delta(&mut self, payload: &Value, kind: &str) {
        let (Some(id), Some(delta)) = (string(&payload["itemId"]), string(&payload["delta"]))
        else {
            return;
        };
        let item = self.item(id);
        if item.completed || (!item.raw["type"].is_null() && item.raw["type"] != kind) {
            return;
        }
        item.raw["type"] = json!(kind);
        if kind == "agentMessage" {
            item.text.get_or_insert_default().push_str(delta);
            if payload["phase"].is_string() {
                item.raw["phase"] = payload["phase"].clone();
            }
        } else if let Some(index) = payload["summaryIndex"].as_u64() {
            item.summary_parts.entry(index).or_default().push_str(delta);
        }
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
