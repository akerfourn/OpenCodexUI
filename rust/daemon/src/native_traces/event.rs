use serde_json::{Map, Value, json};

use super::mapping::Target;

pub(super) struct Event {
    sequence: u64,
    pub origin: &'static str,
    pub name: String,
    pub turn: Option<String>,
    pub item: Option<String>,
    pub details: Map<String, Value>,
    at: String,
    last_at: String,
    pub count: u64,
}

impl Event {
    /// Begins a trace entry without storing input or output text.
    pub fn new(
        sequence: u64,
        origin: &'static str,
        name: &str,
        target: &Target<'_>,
        at: &str,
    ) -> Self {
        Self {
            sequence,
            origin,
            name: name.to_owned(),
            turn: target.turn.map(str::to_owned),
            item: target.item.map(str::to_owned),
            details: target.details.clone(),
            at: at.to_owned(),
            last_at: at.to_owned(),
            count: 1,
        }
    }

    /// Coalesces only adjacent events from the same processing stage and target.
    pub fn merge(&mut self, next: &Self, diagnostic: bool) -> bool {
        if self.origin != next.origin
            || self.name != next.name
            || self.turn != next.turn
            || self.item != next.item
        {
            return false;
        }
        let streaming = if diagnostic {
            self.name.ends_with("Delta")
                || self.name.ends_with("/delta")
                || self.name == "message.delta"
        } else {
            matches!(
                self.name.as_str(),
                "item/agentMessage/delta"
                    | "item/reasoning/summaryTextDelta"
                    | "item/reasoning/textDelta"
                    | "command/exec/outputDelta"
                    | "process/outputDelta"
                    | "item/commandExecution/outputDelta"
                    | "item/fileChange/outputDelta"
                    | "item/mcpToolCall/progress"
                    | "turn/diff/updated"
                    | "message.delta"
                    | "activity.updated"
            )
        };
        if !streaming {
            return false;
        }
        self.count += 1;
        self.last_at.clone_from(&next.at);
        for (key, value) in &next.details {
            let increment = if diagnostic {
                matches!(key.as_str(), "deltaLength" | "messageTextLength")
            } else {
                key.ends_with("Length")
            };
            let merged = if increment
                && let Some((old, new)) = self
                    .details
                    .get(key)
                    .and_then(Value::as_u64)
                    .zip(value.as_u64())
            {
                json!(old.saturating_add(new))
            } else {
                value.clone()
            };
            self.details.insert(key.clone(), merged);
        }
        true
    }

    /// Uses the legacy general event DTO, including explicit source ownership.
    pub fn journal(&self, source: Option<&str>, thread: &str) -> Value {
        let mut entry = self.encode(format!("thread-event-{}", self.sequence), thread);
        entry["sourceId"] = json!(source);
        entry["stage"] = json!(self.origin);
        entry
    }

    /// Uses the developer turn trace DTO with its separate origin and ID namespace.
    pub fn diagnostic(&self, id: u64, thread: &str) -> Value {
        let mut entry = self.encode(
            format!("turn-diagnostic-{id}:event-{}", self.sequence),
            thread,
        );
        entry["source"] = json!(self.origin);
        entry
    }

    /// Encodes the routing and timing fields shared by both trace views.
    fn encode(&self, id: String, thread: &str) -> Value {
        json!({"id":id,"sequence":self.sequence,"eventName":self.name,"threadId":thread,
            "turnId":self.turn,"itemId":self.item,"occurredAt":self.at,"lastOccurredAt":self.last_at,
            "count":self.count,"details":self.details})
    }
}
