use std::collections::{HashMap, hash_map::Entry};
use std::io;
use std::sync::mpsc::Sender;

use serde_json::{Value, json};

const MAX_REPLY_BYTES: usize = 1024 * 1024;
const MAX_ITEMS: usize = 64;

/// Keeps ephemeral task conversations out of the desktop chat events and cache.
#[derive(Default)]
pub(crate) struct PrivateTurns {
    sources: HashMap<String, HashMap<String, Turn>>,
}

struct Turn {
    spark: bool,
    completion: Option<Sender<io::Result<Value>>>,
    turn_id: Option<String>,
    items: Vec<AgentItem>,
    bytes: usize,
}

struct AgentItem {
    id: String,
    is_final: bool,
    text: String,
}

impl PrivateTurns {
    /// Registers a source-owned thread before submitting its single private turn.
    pub fn watch(
        &mut self,
        source: String,
        thread: String,
        spark: bool,
        completion: Sender<io::Result<Value>>,
    ) -> io::Result<Value> {
        match self.sources.entry(source).or_default().entry(thread) {
            Entry::Vacant(slot) => {
                slot.insert(Turn {
                    spark,
                    completion: Some(completion),
                    turn_id: None,
                    items: Vec::new(),
                    bytes: 0,
                });
                Ok(Value::Null)
            }
            Entry::Occupied(_) => Err(io::Error::other(
                "This private Codex thread is already in use.",
            )),
        }
    }

    /// Consumes notifications for private threads even after their result has been delivered.
    pub fn receive(&mut self, source: &str, event: &Value) -> bool {
        let payload = &event["payload"];
        let thread_id = payload["threadId"]
            .as_str()
            .or_else(|| payload["thread"]["id"].as_str());
        let Some(turn) = thread_id.and_then(|id| self.sources.get_mut(source)?.get_mut(id)) else {
            return false;
        };
        if turn.completion.is_some() {
            turn.receive(event["kind"].as_str().unwrap_or_default(), payload);
        }
        true
    }

    /// Removes a completed or canceled task after the thread subscription has closed.
    pub fn release(&mut self, source: &str, thread: &str) {
        let Some(threads) = self.sources.get_mut(source) else {
            return;
        };
        threads.remove(thread);
        if threads.is_empty() {
            self.sources.remove(source);
        }
    }

    /// Fails waiters immediately if their source closes during generation.
    pub fn disconnect(&mut self, source: &str, message: &str) {
        if let Some(threads) = self.sources.remove(source) {
            for mut turn in threads.into_values() {
                turn.finish(Err(io::Error::new(io::ErrorKind::BrokenPipe, message)));
            }
        }
    }

    /// Holds the source open during the gap between registering and submitting a turn.
    pub fn busy(&self, source: &str) -> bool {
        self.sources
            .get(source)
            .is_some_and(|threads| threads.values().any(|turn| turn.completion.is_some()))
    }

    /// Reports whether a Spark commit-generation turn owns the current quota notification.
    pub fn spark_active(&self, source: &str) -> bool {
        self.sources
            .get(source)
            .is_some_and(|threads| threads.values().any(|turn| turn.spark))
    }

    /// Keeps private command-generation payloads out of conversation diagnostics.
    pub fn contains(&self, source: &str, thread: &str) -> bool {
        self.sources
            .get(source)
            .is_some_and(|threads| threads.contains_key(thread))
    }
}

impl Turn {
    /// Accumulates only agent output from the task's turn and completes its private waiter once.
    fn receive(&mut self, kind: &str, payload: &Value) {
        if kind == "thread.closed" {
            return self.finish(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Codex closed the private thread before completing its turn.",
            )));
        }
        let Some(turn_id) = payload["turnId"]
            .as_str()
            .or_else(|| payload["turn"]["id"].as_str())
        else {
            return;
        };
        let current = self.turn_id.get_or_insert_with(|| turn_id.into());
        if current != turn_id {
            return;
        }
        match kind {
            "item.started" | "item.completed" if payload["item"]["type"] == "agentMessage" => {
                self.capture_item(kind, &payload["item"]);
            }
            "text.delta" => {
                if let (Some(id), Some(text)) =
                    (payload["itemId"].as_str(), payload["delta"].as_str())
                {
                    self.capture(id, false, text, false);
                }
            }
            "turn.completed" => {
                let turn = &payload["turn"];
                let streamed = self
                    .items
                    .iter()
                    .rev()
                    .find(|item| item.is_final && !item.text.is_empty())
                    .or_else(|| self.items.iter().rev().find(|item| !item.text.is_empty()));
                let text = completed_text(turn).or_else(|| streamed.map(|item| item.text.as_str()));
                if text.is_some_and(|text| text.len() > MAX_REPLY_BYTES) {
                    self.finish(Err(too_large()));
                    return;
                }
                self.finish(Ok(json!({
                    "id":turn_id,"status":turn["status"],"error":turn["error"],"text":text
                })));
            }
            _ => {}
        }
    }

    /// Records a message phase and accepts a complete item when Codex supplies one.
    fn capture_item(&mut self, kind: &str, item: &Value) {
        if let Some(id) = item["id"].as_str() {
            let complete = kind == "item.completed" && item["text"].is_string();
            let text = if complete {
                item["text"].as_str().unwrap_or_default()
            } else {
                ""
            };
            self.capture(id, item["phase"] == "final_answer", text, complete);
        }
    }

    /// Bounds partial agent messages and keeps their original order for the final-answer fallback.
    fn capture(&mut self, id: &str, is_final: bool, text: &str, replace: bool) {
        let index = self.items.iter().position(|item| item.id == id);
        let replaced = if replace {
            index.map_or(0, |index| self.items[index].text.len())
        } else {
            0
        };
        let bytes = self.bytes - replaced + text.len();
        if bytes > MAX_REPLY_BYTES || (index.is_none() && self.items.len() >= MAX_ITEMS) {
            self.finish(Err(too_large()));
            return;
        }
        let item = match index {
            Some(index) => &mut self.items[index],
            None => {
                self.items.push(AgentItem {
                    id: id.into(),
                    is_final: false,
                    text: String::new(),
                });
                self.items.last_mut().unwrap()
            }
        };
        if replace {
            item.text.clear();
        }
        item.is_final |= is_final;
        item.text.push_str(text);
        self.bytes = bytes;
    }

    /// Releases the accumulator and returns a single correlated task result.
    fn finish(&mut self, result: io::Result<Value>) {
        if let Some(completion) = self.completion.take() {
            let _ = completion.send(result);
        }
        self.items.clear();
        self.bytes = 0;
    }
}

/// Prefers the final assistant item from full turn details when available.
fn completed_text(turn: &Value) -> Option<&str> {
    let mut messages = turn["items"]
        .as_array()?
        .iter()
        .rev()
        .filter(|item| item["type"] == "agentMessage");
    messages
        .clone()
        .find(|item| item["phase"] == "final_answer")
        .or_else(|| messages.next())
        .and_then(|item| item["text"].as_str())
}

/// Keeps oversized model replies out of the application mailbox.
fn too_large() -> io::Error {
    io::Error::other("Codex returned too much output for the private turn.")
}
