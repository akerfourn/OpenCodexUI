use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::{Arc, mpsc::Sender};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_catalog::Source;
use crate::application_codex::{CodexSessions, SESSION_OPEN_ID};
use crate::application_wire::invalid;
use crate::native_command_runs::{CommandRun, CommandRuns};
use crate::{approval_wire, native_chat_mapping};

type Reply = Sender<io::Result<Value>>;
pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(31);

/// Internal commands from Rust application tasks to the relay owner.
#[derive(Clone)]
pub(crate) enum NativeCommand {
    Connect {
        source: Arc<Source>,
        explicit: bool,
        restart: bool,
        force: bool,
    },
    Stop {
        source_id: String,
        force: bool,
    },
    Snapshots(Vec<String>),
    Ready {
        source_id: String,
    },
    WatchProcess {
        source_id: String,
        generation: u64,
        handle: String,
    },
    ForgetProcess {
        source_id: String,
        handle: String,
    },
    StartRun {
        generation: u64,
        run: Arc<CommandRun>,
    },
    RejectRun {
        source_id: String,
        id: String,
    },
    StopRun {
        id: String,
    },
    Rpc {
        source_id: String,
        generation: u64,
        method: &'static str,
        params: Value,
    },
    Decide {
        id: String,
        decision: Value,
    },
}

/// Correlates a local task independently of renderer or Codex request IDs.
#[derive(Clone)]
pub(crate) struct NativeCall {
    pub command: NativeCommand,
    pub reply: Reply,
}

#[derive(Default)]
struct Instance {
    generation: u64,
    connection_key: Value,
    ready: bool,
    codex_home: Option<String>,
    manually_stopped: bool,
    opening: Vec<Reply>,
    error: Option<String>,
}

struct PendingApproval {
    source_id: String,
    wire_id: Value,
    choices: Vec<Value>,
}

/// Owns application calls and approval identities over the same relays used by headless clients.
#[derive(Default)]
pub(crate) struct NativeSessions {
    instances: BTreeMap<String, Instance>,
    pending: HashMap<u64, (String, Reply, Instant)>,
    processes: HashMap<(String, String), (Reply, Instant)>,
    runs: CommandRuns,
    approvals: HashMap<String, PendingApproval>,
    next_id: u64,
}

impl NativeSessions {
    /// Reserves a source for the application API while its relay is opening or ready.
    pub fn owns(&self, source_id: &str) -> bool {
        self.instances
            .get(source_id)
            .is_some_and(|instance| instance.ready || !instance.opening.is_empty())
    }

    /// Services an application task while the main loop continues to pump engine frames.
    pub fn command(
        &mut self,
        call: NativeCall,
        codex: &mut CodexSessions,
        launch: impl FnOnce(&mut CodexSessions, &Source) -> io::Result<()>,
    ) -> Vec<Value> {
        let now = Instant::now();
        self.pending.retain(|_, (_, _, deadline)| *deadline > now);
        self.processes.retain(|_, (_, deadline)| *deadline > now);
        let NativeCall { command, reply } = call;
        let mut events = Vec::new();
        match command {
            NativeCommand::Connect {
                source,
                explicit,
                restart,
                force,
            } => {
                let before = self.snapshot(&source.id);
                if restart && let Err(error) = self.stop(codex, &source.id, force, &mut events) {
                    answer(reply, Err(error));
                    return events;
                }
                self.connect(codex, &source, explicit, reply, launch);
                if restart || self.snapshot(&source.id) != before {
                    events.push(self.changed(&source.id));
                }
            }
            NativeCommand::Stop { source_id, force } => {
                let result = self
                    .stop(codex, &source_id, force, &mut events)
                    .map(|()| self.snapshot(&source_id));
                answer(reply, result);
            }
            NativeCommand::Snapshots(ids) => {
                answer(
                    reply,
                    Ok(Value::Array(
                        ids.iter().map(|id| self.snapshot(id)).collect(),
                    )),
                );
            }
            NativeCommand::Ready { source_id } => {
                let generation = self
                    .instances
                    .get(&source_id)
                    .filter(|instance| instance.ready)
                    .filter(|_| {
                        !self
                            .pending
                            .values()
                            .any(|(source, _, _)| source == &source_id)
                    })
                    .filter(|_| {
                        !self
                            .processes
                            .keys()
                            .any(|(source, _)| source == &source_id)
                    })
                    .filter(|_| {
                        !self
                            .approvals
                            .values()
                            .any(|approval| approval.source_id == source_id)
                    })
                    .filter(|_| !self.runs.busy(&source_id))
                    .map(|instance| instance.generation);
                answer(reply, Ok(json!(generation)));
            }
            NativeCommand::WatchProcess {
                source_id,
                generation,
                handle,
            } => {
                if self
                    .instances
                    .get(&source_id)
                    .is_some_and(|instance| instance.ready && instance.generation == generation)
                {
                    self.processes
                        .insert((source_id, handle), (reply, now + CALL_TIMEOUT));
                } else {
                    answer(reply, Err(disconnected("The owning source closed.")));
                }
            }
            NativeCommand::ForgetProcess { source_id, handle } => {
                self.processes.remove(&(source_id, handle));
                answer(reply, Ok(Value::Null));
            }
            NativeCommand::StartRun { generation, run } => {
                let ready = self
                    .instances
                    .get(&run.source)
                    .is_some_and(|instance| instance.ready && instance.generation == generation);
                let result = if ready {
                    self.runs.insert(run).map(|event| {
                        events.push(event);
                        Value::Null
                    })
                } else {
                    Err(disconnected("The command's source closed."))
                };
                answer(reply, result);
            }
            NativeCommand::RejectRun { source_id, id } => {
                events.extend(self.runs.rejected(&id, &source_id));
                answer(reply, Ok(Value::Null));
            }
            NativeCommand::StopRun { id } => {
                if let Some(source) = self.runs.stop(&id) {
                    let generation = self
                        .instances
                        .get(&source)
                        .map_or(0, |instance| instance.generation);
                    self.call(
                        codex,
                        source,
                        generation,
                        "opencodex/process/kill",
                        json!({"processHandle":id}),
                        reply,
                    );
                } else {
                    answer(reply, Ok(json!({"ok":true})));
                }
            }
            NativeCommand::Rpc {
                source_id,
                generation,
                method,
                params,
            } => {
                self.call(codex, source_id, generation, method, params, reply);
            }
            NativeCommand::Decide { id, decision } => {
                let result = self.decide(codex, &id, &decision).map(|()| {
                    events.push(approval_resolved(&id));
                    Value::Null
                });
                answer(reply, result);
            }
        }
        events
    }

    /// Completes opens, RPCs and explicit acknowledgements, then maps streaming notifications.
    pub fn receive(
        &mut self,
        source_id: &str,
        frame: &Value,
        codex: &mut CodexSessions,
    ) -> Vec<Value> {
        if frame["id"] == SESSION_OPEN_ID {
            return self.opened(codex, source_id, frame);
        }
        if frame["method"] == "opencodex/approvals/requested" {
            return self
                .requested_approval(source_id, frame)
                .into_iter()
                .collect();
        }
        if frame["method"] == "serverRequest/resolved" {
            let wire_id = &frame["params"]["requestId"];
            let id = self
                .approvals
                .iter()
                .find(|(_, approval)| {
                    approval.source_id == source_id && approval.wire_id == *wire_id
                })
                .map(|(id, _)| id.clone());
            return id
                .into_iter()
                .map(|id| {
                    self.approvals.remove(&id);
                    approval_resolved(&id)
                })
                .collect();
        }
        if frame["method"] == "opencodex/chat/event" {
            return native_chat_mapping::events(source_id, &frame["params"]);
        }
        if frame["method"] == "opencodex/source/event" {
            let kind = frame["params"]["kind"].as_str().unwrap_or_default();
            let event = &frame["params"]["payload"];
            if kind == "process.exited"
                && let Some(handle) = event["processHandle"].as_str()
                && let Some((reply, _)) = self.processes.remove(&(source_id.into(), handle.into()))
            {
                answer(reply, Ok(event.clone()));
                return Vec::new();
            }
            return self.runs.event(source_id, kind, event);
        }
        if frame["method"].is_string() && !frame["id"].is_null() {
            let _ = codex.send(source_id, &json!({"jsonrpc": "2.0", "id": frame["id"],
                "error": {"code": -32601, "message": "This application does not handle this reverse request."}}));
            return Vec::new();
        }
        if let Some(id) = frame["id"].as_u64()
            && self
                .pending
                .get(&id)
                .is_some_and(|(source, _, _)| source == source_id)
            && let Some((_, reply, _)) = self.pending.remove(&id)
        {
            answer(reply, rpc_result(frame));
        }
        Vec::new()
    }

    /// Fails pending work and removes approvals as soon as the owning relay disappears.
    pub fn disconnected(&mut self, source_id: &str, message: &str) -> Vec<Value> {
        let instance = self.instances.entry(source_id.to_owned()).or_default();
        instance.error = Some(message.to_owned());
        let mut events = self.retire(source_id, message);
        events.push(self.changed(source_id));
        events
    }

    /// Joins in-progress initialization or creates a new generation for a source.
    fn connect(
        &mut self,
        codex: &mut CodexSessions,
        source: &Source,
        explicit: bool,
        reply: Reply,
        launch: impl FnOnce(&mut CodexSessions, &Source) -> io::Result<()>,
    ) {
        let instance = self.instances.entry(source.id.clone()).or_default();
        let connection_key = source.connection_key();
        if (instance.ready || !instance.opening.is_empty())
            && instance.connection_key != connection_key
        {
            answer(
                reply,
                Err(invalid(
                    "The Codex source configuration changed. Restart its instance.",
                )),
            );
            return;
        }
        if instance.ready {
            answer(reply, Ok(connected(instance)));
            return;
        }
        if !instance.opening.is_empty() {
            instance.opening.push(reply);
            return;
        }
        if instance.manually_stopped && !explicit {
            answer(
                reply,
                Err(invalid("The Codex source was stopped manually.")),
            );
            return;
        }
        instance.manually_stopped = false;
        instance.error = None;
        match launch(codex, source) {
            Ok(()) => {
                instance.generation += 1;
                instance.connection_key = connection_key;
                instance.opening.push(reply);
            }
            Err(error) => {
                instance.error = Some(error.to_string());
                answer(reply, Err(error));
            }
        }
    }

    /// Publishes readiness only after Codex has accepted its handshake.
    fn opened(&mut self, codex: &mut CodexSessions, source_id: &str, frame: &Value) -> Vec<Value> {
        let instance = self
            .instances
            .get_mut(source_id)
            .expect("owned native source");
        let ready = frame["result"]["status"] == "ready";
        if ready {
            instance.ready = true;
            instance.codex_home = frame["result"]["codexHome"].as_str().map(str::to_owned);
            let mut result = connected(instance);
            result["opened"] = json!(true);
            for reply in instance.opening.drain(..) {
                answer(reply, Ok(result.clone()));
            }
            return vec![self.changed(source_id)];
        }
        let message = frame["error"]["message"]
            .as_str()
            .unwrap_or("Could not initialize Codex.");
        let _ = codex.close(source_id);
        self.disconnected(source_id, message)
    }

    /// Sends one RPC only if the task still holds the same initialized source generation.
    fn call(
        &mut self,
        codex: &mut CodexSessions,
        source_id: String,
        generation: u64,
        method: &str,
        params: Value,
        reply: Reply,
    ) {
        if !self
            .instances
            .get(&source_id)
            .is_some_and(|instance| instance.ready && instance.generation == generation)
        {
            answer(
                reply,
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "The Codex session has changed.",
                )),
            );
            return;
        }
        self.next_id += 1;
        let id = self.next_id;
        let mut frame = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if !params.is_null() {
            frame["params"] = params;
        }
        match codex.send(&source_id, &frame) {
            Ok(()) => {
                self.pending
                    .insert(id, (source_id, reply, Instant::now() + CALL_TIMEOUT));
            }
            Err(error) => answer(reply, Err(error)),
        }
    }

    /// Closes an application session and fails its callers before another generation can replace it.
    fn stop(
        &mut self,
        codex: &mut CodexSessions,
        source_id: &str,
        force: bool,
        events: &mut Vec<Value>,
    ) -> io::Result<()> {
        if !self.owns(source_id) && codex.contains(source_id) {
            return Err(invalid("This source belongs to a raw Codex session."));
        }
        if !force
            && (codex.source_has_active_turns(source_id)
                || self.runs.busy(source_id)
                || self.processes.keys().any(|(source, _)| source == source_id)
                || self
                    .pending
                    .values()
                    .any(|(source, _, _)| source == source_id)
                || self
                    .approvals
                    .values()
                    .any(|approval| approval.source_id == source_id))
        {
            return Err(invalid("The Codex source is busy."));
        }
        let result = codex.close(source_id);
        let instance = self.instances.entry(source_id.to_owned()).or_default();
        instance.manually_stopped = true;
        instance.error = result.as_ref().err().map(ToString::to_string);
        events.extend(self.retire(source_id, "The Codex source stopped."));
        events.push(self.changed(source_id));
        result
    }

    /// Removes every in-memory correlation belonging to the retired source.
    fn retire(&mut self, source_id: &str, message: &str) -> Vec<Value> {
        let instance = self
            .instances
            .get_mut(source_id)
            .expect("known native source");
        instance.ready = false;
        for reply in instance.opening.drain(..) {
            answer(reply, Err(disconnected(message)));
        }
        self.pending.retain(|_, (source, reply, _)| {
            if source != source_id {
                return true;
            }
            let _ = reply.send(Err(disconnected(message)));
            false
        });
        self.processes.retain(|(source, _), (reply, _)| {
            if source != source_id {
                return true;
            }
            let _ = reply.send(Err(disconnected(message)));
            false
        });
        let mut events = self.runs.retire(source_id);
        self.approvals.retain(|id, pending| {
            if pending.source_id != source_id {
                return true;
            }
            events.push(approval_resolved(id));
            false
        });
        events
    }

    /// Gives renderer approvals globally distinct identities across sources and restarts.
    fn requested_approval(&mut self, source_id: &str, frame: &Value) -> Option<Value> {
        let request = &frame["params"];
        let details = &request["details"];
        let kind = match request["kind"].as_str()? {
            "command" | "legacyCommand" => "command",
            "fileChange" | "legacyFileChange" => "fileChange",
            "permissions" => "permissions",
            _ => return None,
        };
        let choices = approval_choices(&details["availableDecisions"]);
        let id = Uuid::new_v4().to_string();
        self.approvals.insert(
            id.clone(),
            PendingApproval {
                source_id: source_id.to_owned(),
                wire_id: frame["id"].clone(),
                choices: choices.clone(),
            },
        );
        let title = details["command"]
            .as_str()
            .or(details["grantRoot"].as_str())
            .unwrap_or(match kind {
                "permissions" => "Permissions requested",
                _ => "Approval required",
            });
        Some(json!({"type": "approval.requested", "approval": {
            "id": id, "sourceId": source_id, "threadId": details["threadId"], "kind": kind,
            "title": title, "body": details.to_string(), "reason": details["reason"],
            "command": details["command"], "cwd": details["cwd"], "grantRoot": details["grantRoot"],
            "permissions": details["permissions"], "choices": choices,
        }}))
    }

    /// Applies an explicit decision only against the approval and choices presented to the user.
    fn decide(&mut self, codex: &mut CodexSessions, id: &str, decision: &Value) -> io::Result<()> {
        let approval = self
            .approvals
            .get(id)
            .ok_or_else(|| invalid("This approval is no longer pending."))?;
        if !approval.choices.contains(decision) {
            return Err(invalid("This approval decision was not offered."));
        }
        codex.send(
            &approval.source_id,
            &json!({"jsonrpc": "2.0", "id": approval.wire_id,
            "result": {"opencodexDecision": decision}}),
        )?;
        self.approvals.remove(id);
        Ok(())
    }

    /// Reports instance state without probing an unrelated source.
    fn snapshot(&self, source_id: &str) -> Value {
        let instance = self.instances.get(source_id);
        let phase = match instance {
            Some(instance) if instance.ready => "ready",
            Some(instance) if !instance.opening.is_empty() => "starting",
            Some(instance) if instance.error.is_some() => "error",
            _ => "stopped",
        };
        json!({"sourceId": source_id, "phase": phase, "isActive": matches!(phase, "ready" | "starting"),
            "manuallyStopped": instance.is_some_and(|instance| instance.manually_stopped),
            "error": instance.and_then(|instance| instance.error.as_deref())})
    }

    /// Wraps a state change in the renderer's existing source event.
    fn changed(&self, source_id: &str) -> Value {
        json!({"type": "sourceInstances.changed", "snapshot": self.snapshot(source_id)})
    }
}

/// Returns capabilities observed during the current source handshake.
fn connected(instance: &Instance) -> Value {
    json!({"generation":instance.generation,"phase":"ready","codexHome":instance.codex_home})
}

/// Retains valid engine choices and always offers a negative answer.
fn approval_choices(value: &Value) -> Vec<Value> {
    let defaults = json!(["accept", "acceptForSession", "decline", "cancel"]);
    let mut choices = value
        .as_array()
        .unwrap_or(defaults.as_array().unwrap())
        .iter()
        .filter(|decision| approval_wire::valid_decision(decision))
        .cloned()
        .collect::<Vec<_>>();
    if !choices.contains(&json!("decline")) {
        choices.push(json!("decline"));
    }
    choices
}

/// Uses the opaque application approval identity in removal events.
fn approval_resolved(id: &str) -> Value {
    json!({"type": "approval.resolved", "approvalId": id})
}

/// Keeps engine rejection distinct from an unknown outcome after disconnection.
fn rpc_result(frame: &Value) -> io::Result<Value> {
    if let Some(error) = frame.get("error") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            error["message"]
                .as_str()
                .unwrap_or("Codex rejected the request."),
        ));
    }
    frame
        .get("result")
        .cloned()
        .ok_or_else(|| invalid("Codex returned no response result."))
}

/// Returns a result only if the application task is still waiting for it.
fn answer(reply: Reply, result: io::Result<Value>) {
    let _ = reply.send(result);
}

/// Describes a connection loss without claiming an in-flight call was rejected by Codex.
fn disconnected(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, message.to_owned())
}
