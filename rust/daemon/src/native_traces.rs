mod diagnostic;
mod event;
mod mapping;

use std::collections::{HashMap, VecDeque};

use rusqlite::Connection;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::native_profile::string;
use crate::native_runtime::Context;
use diagnostic::Turns;
use event::Event;
use mapping::Target;

const MAX_THREADS: usize = 256;
const MAX_ENTRIES: usize = 500;

type ThreadKey = (Option<String>, String);

/// Journals conversation events in the application connection that owns the engine relay.
#[derive(Default)]
pub(crate) struct Store {
    threads: HashMap<ThreadKey, Thread>,
    journal_sequence: u64,
    diagnostic_sequence: u64,
    diagnostic_event_sequence: u64,
    touched: u64,
    clock: Option<Connection>,
}

#[derive(Default)]
struct Thread {
    journal: VecDeque<Event>,
    truncated: bool,
    turns: Turns,
    touched: u64,
    execution: Option<Execution>,
}

/// Keeps requested execution metadata until the engine identifies the pending turn.
struct Execution {
    ticket: String,
    turn: Option<String>,
    settings: Value,
}

impl Store {
    /// Captures a raw notification before the normalized event reaches the renderer.
    pub fn raw(&mut self, source: &str, frame: &Value, developer: bool) -> Vec<Value> {
        let Some((method, params)) = mapping::notification(frame) else {
            return Vec::new();
        };
        let Some(target) = mapping::raw(source, method, params) else {
            return Vec::new();
        };
        let mut updates = Vec::new();
        if let Some(at) = self.now() {
            let key = self.touch(target.source, target.thread);
            let thread = self
                .threads
                .get_mut(&key)
                .expect("registered journal thread");
            if method == "turn/started"
                && let Some(execution) = &mut thread.execution
                && execution.turn.is_none()
            {
                execution.turn = target.turn.map(str::to_owned);
            }
            if developer {
                updates.extend(thread.turns.observe_raw(
                    method,
                    params,
                    &target,
                    &at,
                    &mut self.diagnostic_sequence,
                    &mut self.diagnostic_event_sequence,
                ));
            }
            updates.extend(thread.append(
                "received",
                method,
                &target,
                &at,
                &mut self.journal_sequence,
            ));
        }
        updates
    }

    /// Records a normalized event while keeping trace updates out of their own journal.
    pub fn backend(&mut self, event: &Value, developer: bool) -> Vec<Value> {
        let Some(target) = mapping::backend(event) else {
            return Vec::new();
        };
        let Some(at) = self.now() else {
            return Vec::new();
        };
        let name = event["type"].as_str().unwrap_or_default();
        let key = self.touch(target.source, target.thread);
        let thread = self
            .threads
            .get_mut(&key)
            .expect("registered journal thread");
        let mut updates = Vec::new();
        updates.extend(thread.append("ui-emitted", name, &target, &at, &mut self.journal_sequence));
        if developer {
            updates.extend(thread.turns.observe_backend(
                event,
                &target,
                &at,
                &mut self.diagnostic_event_sequence,
            ));
        }
        updates
    }

    /// Records client dispatch metadata, with the supplied prompt kept only in the developer trace.
    pub fn requested(&mut self, request: &Value, developer: bool) -> Vec<Value> {
        let Some((thread_id, name)) =
            string(&request["threadId"]).zip(string(&request["requestType"]))
        else {
            return Vec::new();
        };
        let Some(at) = self.now() else {
            return Vec::new();
        };
        let key = self.touch(string(&request["sourceId"]), thread_id);
        let thread = self
            .threads
            .get_mut(&key)
            .expect("registered journal thread");
        let target = Target {
            source: string(&request["sourceId"]),
            thread: thread_id,
            turn: string(&request["turnId"]),
            item: None,
            details: request["details"].as_object().cloned().unwrap_or_default(),
        };
        if name == "turn.start"
            && let Some(ticket) = string(&request["ticket"])
        {
            thread.execution = Some(Execution {
                ticket: ticket.into(),
                turn: None,
                settings: json!({
                    "model":request["details"]["model"],"effort":request["details"]["reasoningEffort"],
                    "serviceTier":request["details"]["serviceTier"],
                }),
            });
        }
        let mut updates = Vec::new();
        if developer && request["diagnostic"].is_object() {
            updates.extend(thread.turns.requested(
                request,
                &target,
                &at,
                &mut self.diagnostic_sequence,
                &mut self.diagnostic_event_sequence,
            ));
        }
        updates.extend(thread.append(
            "client-requested",
            name,
            &target,
            &at,
            &mut self.journal_sequence,
        ));
        updates
    }

    /// Resolves an acknowledgement by ticket instead of guessing the latest steering request.
    pub fn responded(&mut self, reply: &Value, developer: bool) -> Option<Value> {
        let thread = string(&reply["threadId"])?;
        let source = string(&reply["sourceId"]);
        let at = if developer { self.now() } else { None };
        let key = (source.map(str::to_owned), thread.to_owned());
        let state = self.threads.get_mut(&key)?;
        if let Some(execution) = &mut state.execution
            && execution.ticket == reply["ticket"]
        {
            if let Some(turn) = string(&reply["turnId"]) {
                execution.turn = Some(turn.into());
            } else if execution.turn.is_none() {
                state.execution = None;
            }
        }
        state.turns.responded(
            reply,
            source,
            thread,
            &at?,
            &mut self.diagnostic_event_sequence,
        )
    }

    /// Supplies requested settings only for a notification with the confirmed source and turn.
    pub fn usage_execution(&self, event: &Value) -> Option<&Value> {
        let source = string(&event["sourceId"])?;
        let payload = &event["payload"];
        let thread = string(&payload["threadId"])?;
        let turn = string(&payload["turnId"])?;
        let execution = self
            .threads
            .get(&(Some(source.into()), thread.into()))?
            .execution
            .as_ref()?;
        (execution.turn.as_deref() == Some(turn)).then_some(&execution.settings)
    }

    /// Returns only entries from the requested source and thread.
    pub fn read(&self, request: &Value, developer: bool) -> Value {
        let source = string(&request["sourceId"]);
        let thread = request["threadId"].as_str().unwrap_or_default();
        let stored = self
            .threads
            .get(&(source.map(str::to_owned), thread.to_owned()));
        if request["type"] == "threads.turnDiagnostic.read" {
            if !developer {
                return Value::Null;
            }
            return stored
                .and_then(|stored| {
                    stored
                        .turns
                        .read(source, thread, string(&request["turnId"])?)
                })
                .unwrap_or(Value::Null);
        }
        let limit = request["limit"]
            .as_f64()
            .filter(|limit| *limit > 0.0)
            .map(|limit| (limit as usize).clamp(1, MAX_ENTRIES))
            .unwrap_or(MAX_ENTRIES);
        let Some(stored) = stored else {
            return json!({"entries":[],"truncated":false});
        };
        let entries = stored
            .journal
            .iter()
            .skip(stored.journal.len().saturating_sub(limit))
            .map(|event| event.journal(source, thread))
            .collect::<Vec<_>>();
        json!({"entries":entries,"truncated":stored.truncated || stored.journal.len() > limit})
    }

    /// Limits memory across inactive conversations while isolating identical IDs from different sources.
    fn touch(&mut self, source: Option<&str>, thread: &str) -> ThreadKey {
        let key = (source.map(str::to_owned), thread.to_owned());
        if self.threads.len() == MAX_THREADS
            && !self.threads.contains_key(&key)
            && let Some(oldest) = self
                .threads
                .iter()
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(key, _)| key.clone())
        {
            self.threads.remove(&oldest);
        }
        self.touched += 1;
        self.threads.entry(key.clone()).or_default().touched = self.touched;
        key
    }

    /// Uses a private in-memory clock, with no locks on the profile or its cache.
    fn now(&mut self) -> Option<String> {
        let clock = match self.clock {
            Some(ref clock) => clock,
            None => self.clock.insert(Connection::open_in_memory().ok()?),
        };
        clock
            .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
                row.get(0)
            })
            .ok()
    }
}

impl Thread {
    /// Appends a journal event and paces publication of adjacent stream updates.
    fn append(
        &mut self,
        origin: &'static str,
        name: &str,
        target: &Target<'_>,
        at: &str,
        sequence: &mut u64,
    ) -> Option<Value> {
        let next = Event::new(*sequence + 1, origin, name, target, at);
        if let Some(last) = self.journal.back_mut()
            && last.merge(&next, false)
        {
            return (last.count % 10 == 0).then(|| journal_notice(last, target));
        }
        *sequence += 1;
        let notice = journal_notice(&next, target);
        if self.journal.len() == MAX_ENTRIES {
            self.journal.pop_front();
            self.truncated = true;
        }
        self.journal.push_back(next);
        Some(notice)
    }
}

/// Publishes a single journal entry rather than the rest of the session buffer.
fn journal_notice(entry: &Event, target: &Target<'_>) -> Value {
    json!({"type":"thread.eventLog.updated","sourceId":target.source,"threadId":target.thread,
        "entry":entry.journal(target.source,target.thread)})
}

/// Builds the developer-only sanitized shape of prepared Codex input.
fn diagnostic_input(input: &Value) -> Vec<Value> {
    input.as_array().into_iter().flatten().filter_map(|item| {
        Some(match item["type"].as_str()? {
            "text" => json!({"type":"text","text": bounded_prompt(item["text"].as_str().unwrap_or_default())}),
            "skill" => json!({"type":"skill","name":item["name"],"path":item["path"]}),
            "image" => json!({"type":"image","source":"dataUrl","valueLength":mapping::length(&item["url"])}),
            "imageFile" => json!({"type":"localImage","source":"localPath","path":item["path"]}),
            _ => Value::Null,
        })
    }).filter(|item| !item.is_null()).take(128).collect()
}

/// Bounds exceptional prompts in the optional diagnostic view without altering the input sent to Codex.
fn bounded_prompt(value: &str) -> &str {
    const MAX_TEXT_BYTES: usize = 256 * 1024;
    &value[..value.floor_char_boundary(value.len().min(MAX_TEXT_BYTES))]
}

/// Filters request metadata down to a JSON object of scalar values.
fn request_details(text: &str, request: &Value, params: &Value) -> Value {
    let count = |key| request[key].as_array().map_or(0, Vec::len);
    let mut details = Map::from_iter([
        ("inputTextLength".into(), json!(text.encode_utf16().count())),
        ("attachmentCount".into(), json!(count("attachments"))),
        ("referenceCount".into(), json!(count("references"))),
    ]);
    if request["type"] == "turn.start" {
        for (key, field) in [
            ("model", "model"),
            ("reasoningEffort", "effort"),
            ("serviceTier", "serviceTier"),
        ] {
            details.insert(key.into(), params[field].clone());
        }
    }
    Value::Object(details)
}

/// Records a turn dispatch before sending it to the source, excluding attachment bytes.
pub(crate) fn begin_turn(
    context: &Context,
    source: &str,
    thread: &str,
    request: &Value,
    params: &Value,
    resumed: bool,
) -> Uuid {
    let ticket = Uuid::new_v4();
    let text = request["text"].as_str().unwrap_or_default().trim();
    let kind = request["type"].as_str().unwrap_or("turn.start");
    let turn = &params["expectedTurnId"];
    let mut event = json!({"type":"native.trace.request","sourceId":source,"threadId":thread,
        "requestType":kind,"turnId":turn,"ticket":ticket.to_string(),
        "details":request_details(text,request,params)});
    if context.settings["developerMode"] == true {
        event["diagnostic"] = json!({"requestType":kind,
            "rpcMethod":if kind == "turn.steer" { "turn/steer" } else { "turn/start" },
            "threadId":thread,"turnId":turn,"text":bounded_prompt(text),"input":diagnostic_input(&params["input"]),
            "model":params["model"],"reasoningEffort":params["effort"],"serviceTier":params["serviceTier"],
            "resumedExistingThread":resumed});
    }
    let _ = context.emit(event);
    ticket
}

/// Completes the trace ticket with the result observed before downstream cache updates.
pub(crate) fn end_turn(
    context: &Context,
    source: &str,
    thread: &str,
    ticket: Uuid,
    turn: Option<&str>,
    error: Option<&std::io::Error>,
) {
    let _ = context.emit(
        json!({"type":"native.trace.response","sourceId":source,"threadId":thread,
        "ticket":ticket.to_string(),"turnId":turn,"error":error.map(ToString::to_string)}),
    );
}

/// Records the metadata of an explicit goal request without including its objective text.
pub(crate) fn goal(context: &Context, source: &str, thread: &str, method: &str, params: &Value) {
    let details = if method == "thread.goal.set" {
        json!({"hasObjective":!params["objective"].is_null(),"objectiveLength":mapping::length(&params["objective"]),
            "status":params["status"],"hasTokenBudget":params.get("tokenBudget").is_some(),"tokenBudget":params["tokenBudget"]})
    } else {
        json!({})
    };
    let _ = context.emit(
        json!({"type":"native.trace.request","sourceId":source,"threadId":thread,
        "requestType":method,"details":details}),
    );
}
