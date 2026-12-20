use std::collections::VecDeque;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::event::Event;
use super::mapping::{self, Target};
use crate::native_profile::string;

const MAX_TURNS: usize = 32;
const MAX_REQUESTS: usize = 64;
const MAX_EVENTS: usize = 256;

#[derive(Default)]
pub(super) struct Turns(VecDeque<Trace>);

struct Trace {
    id: u64,
    turn: Option<String>,
    status: &'static str,
    started_at: String,
    updated_at: String,
    requests: VecDeque<(String, Value)>,
    events: VecDeque<Event>,
    anomalies: Vec<&'static str>,
    truncated: bool,
    assistant_ids: Vec<String>,
    output_deltas: u64,
    output_length: usize,
    output_hash: Option<String>,
    output: Sha256,
}

impl Turns {
    /// Starts a pending trace or appends a separately correlated steering request.
    pub fn requested(
        &mut self,
        frame: &Value,
        target: &Target<'_>,
        at: &str,
        ids: &mut u64,
        sequences: &mut u64,
    ) -> Option<Value> {
        let ticket = string(&frame["ticket"])?;
        let index = target
            .turn
            .and_then(|turn| self.find(turn))
            .unwrap_or_else(|| self.push(target.turn, at, ids));
        let state = self.0.get_mut(index)?;
        let mut request = frame["diagnostic"].clone();
        request["capturedAt"] = json!(at);
        request["textHash"] = json!(mapping::hash(request["text"].as_str().unwrap_or_default()));
        request["response"] = json!({"status":"pending","turnId":null,"errorMessage":null});
        let context = Target { details:json!({"rpcMethod":request["rpcMethod"],"inputTextHash":request["textHash"],
            "inputTextLength":mapping::length(&request["text"]),"inputElementCount":request["input"].as_array().map_or(0,Vec::len),
            "model":request["model"],"reasoningEffort":request["reasoningEffort"],"serviceTier":request["serviceTier"],
            "resumedExistingThread":request["resumedExistingThread"]}).as_object()?.clone(),
            ..*target };
        if state.requests.len() == MAX_REQUESTS {
            state.requests.pop_front();
            state.truncated = true;
        }
        let name = string(&request["requestType"])?.to_owned();
        state.requests.push_back((ticket.to_owned(), request));
        if state.status == "observed" {
            state.status = if target.turn.is_some() {
                "active"
            } else {
                "pending"
            };
        }
        state.append("request", &name, &context, at, sequences)
    }

    /// Completes the exact request, retaining an already observed terminal status.
    pub fn responded(
        &mut self,
        reply: &Value,
        source: Option<&str>,
        thread: &str,
        at: &str,
        sequences: &mut u64,
    ) -> Option<Value> {
        let ticket = string(&reply["ticket"])?;
        let (state, index) = self.0.iter_mut().rev().find_map(|trace| {
            trace
                .requests
                .iter()
                .position(|(id, _)| id == ticket)
                .map(|index| (trace, index))
        })?;
        let turn = string(&reply["turnId"]);
        let error = string(&reply["error"])
            .map(|text| mapping::truncate(text, 400))
            .or_else(|| turn.is_none().then(|| "Codex returned no turn id.".into()));
        let status = if turn.is_some() && error.is_none() {
            "succeeded"
        } else {
            "failed"
        };
        let request = &mut state.requests.get_mut(index)?.1;
        let name = format!(
            "{}.response",
            request["requestType"].as_str().unwrap_or_default()
        );
        request["response"] = json!({"status":status,"turnId":turn,"errorMessage":error});
        if let Some(turn) = turn {
            state.bind(turn);
            if !matches!(state.status, "completed" | "failed") {
                state.status = "active";
            }
        } else {
            state.status = "failed";
        }
        let mut details = serde_json::Map::from_iter([
            ("responseStatus".into(), json!(status)),
            ("responseTurnId".into(), json!(turn)),
        ]);
        if let Some(error) = error {
            details.insert("errorMessage".into(), json!(error));
        }
        let target = Target {
            source,
            thread,
            turn,
            item: None,
            details,
        };
        state.append("request", &name, &target, at, sequences)
    }

    /// Binds early start events and summarizes assistant deltas without saving their text.
    pub fn observe_raw(
        &mut self,
        name: &str,
        payload: &Value,
        target: &Target<'_>,
        at: &str,
        ids: &mut u64,
        sequences: &mut u64,
    ) -> Option<Value> {
        let exact = target.turn.and_then(|turn| self.find(turn));
        let index = exact
            .or_else(|| {
                self.0
                    .iter()
                    .rposition(|trace| trace.turn.is_none() && trace.status == "pending")
            })
            .or_else(|| {
                (target.turn.is_none()
                    && matches!(
                        name,
                        "thread/status/changed" | "thread/tokenUsage/updated" | "error"
                    ))
                .then(|| self.0.iter().rposition(|trace| trace.status == "active"))
                .flatten()
            })
            .or_else(|| {
                matches!(name, "turn/started" | "turn/completed")
                    .then(|| self.push(target.turn, at, ids))
            })?;
        let state = self.0.get_mut(index)?;
        if let Some(turn) = target.turn.filter(|_| state.turn.is_none()) {
            state.bind(turn);
        }
        let mut details = target.details.clone();
        match name {
            "turn/started" => state.status = "active",
            "turn/completed" => {
                state.complete(payload["turn"]["status"].as_str().unwrap_or_default())
            }
            "item/started" if payload["item"]["type"] == "agentMessage" => {
                state.note_item(string(&payload["item"]["id"]))
            }
            "item/agentMessage/delta" => {
                let delta = payload["delta"].as_str().unwrap_or_default();
                state.note_item(target.item);
                details.insert("deltaHash".into(), json!(mapping::hash(delta)));
                if !delta.is_empty() {
                    state.output.update(delta.as_bytes());
                    state.output_deltas += 1;
                    state.output_length += delta.encode_utf16().count();
                }
            }
            _ => {}
        }
        if name != "turn/completed"
            && target.turn.is_some()
            && matches!(state.status, "completed" | "failed")
        {
            state.anomaly("notification-after-completion");
        }
        let target = Target { details, ..*target };
        state.append("notification", name, &target, at, sequences)
    }

    /// Attaches normalized events to a known trace without creating a turn from the UI.
    pub fn observe_backend(
        &mut self,
        event: &Value,
        target: &Target<'_>,
        at: &str,
        sequences: &mut u64,
    ) -> Option<Value> {
        let name = string(&event["type"])?;
        let index = match target.turn {
            Some(turn) => self.find(turn),
            None if name == "message.started" => {
                self.0.iter().rposition(|trace| trace.turn.is_none())
            }
            None if matches!(name, "thread.turns.synced" | "thread.sync.completed") => {
                self.0.iter().rposition(|trace| trace.status == "active")
            }
            _ => None,
        }?;
        let state = self.0.get_mut(index)?;
        let mut details = target.details.clone();
        match name {
            "turn.started" => state.status = "active",
            "turn.completed" => state.complete(event["turnStatus"].as_str().unwrap_or("completed")),
            "message.delta" => {
                let delta = event["delta"].as_str().unwrap_or_default();
                details.insert("deltaHash".into(), json!(mapping::hash(delta)));
            }
            "message.started" => {
                let text = event["message"]["content"].as_str().unwrap_or_default();
                let hash = mapping::hash(text);
                details.insert(
                    "messageTextLength".into(),
                    json!(text.encode_utf16().count()),
                );
                details.insert("messageTextHash".into(), json!(hash));
                if event["message"]["role"] == "user"
                    && state
                        .requests
                        .back()
                        .is_some_and(|(_, request)| request["textHash"] != hash)
                {
                    state.anomaly("message-content-mismatch");
                }
            }
            _ => {}
        }
        let target = Target { details, ..*target };
        state.append("backend", name, &target, at, sequences)
    }

    /// Returns only the newest diagnostic bound to the exact requested turn.
    pub fn read(&self, source: Option<&str>, thread: &str, turn: &str) -> Option<Value> {
        Some(self.0.get(self.find(turn)?)?.dto(source, thread))
    }

    /// Finds the newest trace with a concrete turn ID.
    fn find(&self, turn: &str) -> Option<usize> {
        self.0
            .iter()
            .rposition(|state| state.turn.as_deref() == Some(turn))
    }

    /// Bounds retained completed and pending traces per conversation.
    fn push(&mut self, turn: Option<&str>, at: &str, ids: &mut u64) -> usize {
        *ids += 1;
        if self.0.len() == MAX_TURNS {
            self.0.pop_front();
        }
        self.0.push_back(Trace {
            id: *ids,
            turn: turn.map(str::to_owned),
            status: if turn.is_none() {
                "pending"
            } else {
                "observed"
            },
            started_at: at.into(),
            updated_at: at.into(),
            requests: VecDeque::new(),
            events: VecDeque::new(),
            anomalies: Vec::new(),
            truncated: false,
            assistant_ids: Vec::new(),
            output_deltas: 0,
            output_length: 0,
            output_hash: None,
            output: Sha256::new(),
        });
        self.0.len() - 1
    }
}

impl Trace {
    /// Associates the first concrete turn and reports inconsistent reply identities.
    fn bind(&mut self, turn: &str) {
        if self.turn.as_deref().is_some_and(|id| id != turn) {
            self.anomaly("turn-id-mismatch");
        } else {
            self.turn = Some(turn.into());
        }
    }

    /// Reports each anomaly once in the trace.
    fn anomaly(&mut self, anomaly: &'static str) {
        if !self.anomalies.contains(&anomaly) {
            self.anomalies.push(anomaly);
        }
    }

    /// Tracks identifiers and lengths instead of the assistant's content.
    fn note_item(&mut self, item: Option<&str>) {
        if let Some(item) = item
            && self.assistant_ids.len() < MAX_EVENTS
            && !self.assistant_ids.iter().any(|id| id == item)
        {
            self.assistant_ids.push(item.into());
        }
    }

    /// Finalizes the accumulated UTF-8 output digest on completion.
    fn complete(&mut self, status: &str) {
        let status = status.to_ascii_lowercase();
        self.status = if ["fail", "error", "interrupt", "cancel"]
            .iter()
            .any(|word| status.contains(word))
        {
            "failed"
        } else {
            "completed"
        };
        self.output_hash = Some(format!("{:x}", self.output.clone().finalize()));
    }

    /// Bounds causal events and suppresses duplicate update notifications for adjacent deltas.
    fn append(
        &mut self,
        origin: &'static str,
        name: &str,
        target: &Target<'_>,
        at: &str,
        sequences: &mut u64,
    ) -> Option<Value> {
        self.updated_at = at.into();
        let event = Event::new(*sequences + 1, origin, name, target, at);
        if let Some(last) = self.events.back_mut()
            && last.merge(&event, true)
        {
            return None;
        }
        *sequences += 1;
        if self.events.len() == MAX_EVENTS {
            self.events.pop_front();
            self.truncated = true;
        }
        self.events.push_back(event);
        Some(
            json!({"type":"thread.turnDiagnostic.updated","sourceId":target.source,
            "threadId":target.thread,"turnId":self.turn,"diagnostic":self.dto(target.source,target.thread)}),
        )
    }

    /// Creates a diagnostic snapshot while keeping the internal request tickets and hasher private.
    fn dto(&self, source: Option<&str>, thread: &str) -> Value {
        json!({"id":format!("turn-diagnostic-{}",self.id),"sourceId":source,"threadId":thread,
            "turnId":self.turn,"status":self.status,"startedAt":self.started_at,"lastUpdatedAt":self.updated_at,
            "requests":self.requests.iter().map(|(_,value)|value).collect::<Vec<_>>(),
            "events":self.events.iter().map(|event|event.diagnostic(self.id,thread)).collect::<Vec<_>>(),
            "response":{"assistantMessageIds":self.assistant_ids,"outputDeltaCount":self.output_deltas,
                "outputLength":self.output_length,"outputHash":self.output_hash},
            "anomalies":self.anomalies,"truncated":self.truncated})
    }
}
