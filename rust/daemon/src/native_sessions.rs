use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::{Arc, mpsc::Sender};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_catalog::Source;
use crate::application_codex::{CodexSessions, SESSION_OPEN_ID};
use crate::application_wire::invalid;
use crate::native_active_turns::ActiveTurns;
use crate::native_command_runs::{CommandRun, CommandRuns};
use crate::native_private_turns::PrivateTurns;
use crate::native_thread_streams::ThreadStreams;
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
    BeginUpdate {
        source_id: String,
    },
    EndUpdate {
        source_id: String,
    },
    Snapshots(Vec<String>),
    ReadActiveTurn {
        source_id: String,
        thread_id: String,
    },
    ReadActiveCommand {
        source_id: String,
        thread_id: String,
        turn_id: String,
        item_id: String,
    },
    ReplayLiveThread {
        source_id: String,
        thread_id: String,
        after: Value,
    },
    Ready {
        source_id: String,
    },
    WatchProcess {
        source_id: String,
        generation: u64,
        handle: String,
        deadline: Instant,
    },
    ForgetProcess {
        source_id: String,
        handle: String,
    },
    WatchPrivateTurn {
        source_id: String,
        generation: u64,
        thread_id: String,
        spark: bool,
        completion: Reply,
    },
    ReleasePrivateTurn {
        source_id: String,
        generation: u64,
        thread_id: String,
    },
    StartRun {
        generation: u64,
        run: Arc<CommandRun>,
        params: Value,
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
    updating: bool,
    opening: Vec<Reply>,
    error: Option<String>,
}

enum StopMode {
    Manual { force: bool },
    Update,
}

struct PendingApproval {
    source_id: String,
    wire_id: Value,
    choices: Vec<Value>,
    view: Value,
}

enum RpcEffect {
    Ordinary,
    StartRun(String),
    StopRun(String),
}

struct PendingRpc {
    source_id: String,
    reply: Reply,
    deadline: Instant,
    effect: RpcEffect,
}

impl PendingRpc {
    /// Associates the wire acknowledgement with its source and optional run transition.
    fn new(source_id: String, reply: Reply, effect: RpcEffect) -> Self {
        Self {
            source_id,
            reply,
            deadline: Instant::now() + CALL_TIMEOUT,
            effect,
        }
    }

    /// Retains a late spawn or kill result while it can still affect an active run.
    fn live(&self, now: Instant, runs: &CommandRuns) -> bool {
        if self.deadline > now {
            return true;
        }
        match &self.effect {
            RpcEffect::Ordinary => false,
            RpcEffect::StartRun(id) | RpcEffect::StopRun(id) => runs.contains(id),
        }
    }
}

/// Owns application calls and approval identities over the same relays used by headless clients.
#[derive(Default)]
pub(crate) struct NativeSessions {
    instances: BTreeMap<String, Instance>,
    pending: HashMap<u64, PendingRpc>,
    processes: HashMap<(String, String), (Reply, Instant)>,
    private_turns: PrivateTurns,
    active_turns: ActiveTurns,
    thread_streams: ThreadStreams,
    runs: CommandRuns,
    approvals: HashMap<String, PendingApproval>,
    next_id: u64,
}

impl NativeSessions {
    /// Reserves a source for the application API while it is opening, ready or updating.
    pub fn owns(&self, source_id: &str) -> bool {
        self.instances.get(source_id).is_some_and(|instance| {
            instance.ready || !instance.opening.is_empty() || instance.updating
        })
    }

    /// Services an application task while the main loop continues to pump engine frames.
    pub fn command(
        &mut self,
        call: NativeCall,
        codex: &mut CodexSessions,
        launch: impl FnOnce(&mut CodexSessions, &Source) -> io::Result<()>,
    ) -> Vec<Value> {
        let now = Instant::now();
        self.pending
            .retain(|_, pending| pending.live(now, &self.runs));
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
                if restart
                    && let Err(error) =
                        self.stop(codex, &source.id, StopMode::Manual { force }, &mut events)
                {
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
                    .stop(codex, &source_id, StopMode::Manual { force }, &mut events)
                    .map(|()| self.snapshot(&source_id));
                answer(reply, result);
            }
            NativeCommand::BeginUpdate { source_id } => {
                let resume = self
                    .instances
                    .get(&source_id)
                    .is_some_and(|instance| instance.ready && !instance.manually_stopped);
                let result = self
                    .stop(codex, &source_id, StopMode::Update, &mut events)
                    .map(|()| json!(resume));
                answer(reply, result);
            }
            NativeCommand::EndUpdate { source_id } => {
                if let Some(instance) = self
                    .instances
                    .get_mut(&source_id)
                    .filter(|instance| instance.updating)
                {
                    instance.updating = false;
                    events.push(self.changed(&source_id));
                    answer(reply, Ok(Value::Null));
                } else {
                    answer(
                        reply,
                        Err(invalid("The Codex source has no active update.")),
                    );
                }
            }
            NativeCommand::Snapshots(ids) => {
                answer(
                    reply,
                    Ok(Value::Array(
                        ids.iter().map(|id| self.snapshot(id)).collect(),
                    )),
                );
            }
            NativeCommand::ReadActiveTurn {
                source_id,
                thread_id,
            } => {
                answer(reply, Ok(self.active_turn_snapshot(&source_id, &thread_id)));
            }
            NativeCommand::ReadActiveCommand {
                source_id,
                thread_id,
                turn_id,
                item_id,
            } => {
                let command = self
                    .active_turns
                    .command(&source_id, &thread_id, &turn_id, &item_id);
                answer(reply, Ok(command.unwrap_or(Value::Null)));
            }
            NativeCommand::ReplayLiveThread {
                source_id,
                thread_id,
                after,
            } => {
                let replay = self.thread_streams.replay(&source_id, &thread_id, &after);
                answer(reply, Ok(replay.unwrap_or(Value::Null)));
            }
            NativeCommand::Ready { source_id } => {
                let ready = self
                    .instances
                    .get(&source_id)
                    .filter(|instance| instance.ready)
                    .filter(|_| {
                        !self
                            .pending
                            .values()
                            .any(|pending| pending.source_id == source_id)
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
                    .map(connected);
                answer(reply, Ok(ready.unwrap_or(Value::Null)));
            }
            NativeCommand::WatchProcess {
                source_id,
                generation,
                handle,
                deadline,
            } => {
                if self
                    .instances
                    .get(&source_id)
                    .is_some_and(|instance| instance.ready && instance.generation == generation)
                {
                    self.processes
                        .insert((source_id, handle), (reply, deadline));
                } else {
                    answer(reply, Err(disconnected("The owning source closed.")));
                }
            }
            NativeCommand::ForgetProcess { source_id, handle } => {
                self.processes.remove(&(source_id, handle));
                answer(reply, Ok(Value::Null));
            }
            NativeCommand::WatchPrivateTurn {
                source_id,
                generation,
                thread_id,
                spark,
                completion,
            } => {
                let result = if self.current_generation(&source_id, generation) {
                    self.private_turns
                        .watch(source_id, thread_id, spark, completion)
                } else {
                    Err(disconnected("The owning source closed."))
                };
                answer(reply, result);
            }
            NativeCommand::ReleasePrivateTurn {
                source_id,
                generation,
                thread_id,
            } => {
                if self.current_generation(&source_id, generation) {
                    self.private_turns.release(&source_id, &thread_id);
                }
                answer(reply, Ok(Value::Null));
            }
            NativeCommand::StartRun {
                generation,
                run,
                params,
            } => {
                let source = run.target.source.clone();
                if !self.current_generation(&source, generation) {
                    answer(reply, Err(disconnected("The command's source closed.")));
                    return events;
                }
                let effect = RpcEffect::StartRun(run.id.clone());
                match self.runs.insert(run) {
                    Ok(event) => {
                        events.push(event);
                        events.extend(self.call(
                            codex,
                            generation,
                            ("opencodex/process/spawn", params),
                            PendingRpc::new(source, reply, effect),
                        ));
                    }
                    Err(error) => answer(reply, Err(error)),
                }
            }
            NativeCommand::StopRun { id } => {
                if let Some(source) = self.runs.stop(&id) {
                    let generation = self
                        .instances
                        .get(&source)
                        .map_or(0, |instance| instance.generation);
                    events.extend(self.call(
                        codex,
                        generation,
                        ("opencodex/process/kill", json!({"processHandle":id})),
                        PendingRpc::new(source, reply, RpcEffect::StopRun(id)),
                    ));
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
                events.extend(self.call(
                    codex,
                    generation,
                    (method, params),
                    PendingRpc::new(source_id, reply, RpcEffect::Ordinary),
                ));
            }
            NativeCommand::Decide { id, decision } => {
                let result = self.decide(codex, &id, &decision).map(|()| {
                    events.extend(self.resolve_approval(&id));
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
            let Some(request) = self.requested_approval(source_id, frame) else {
                return Vec::new();
            };
            let mut events = Vec::new();
            if let Some(thread) = request["approval"]["threadId"].as_str() {
                events.push(self.thread_streams.record(
                    source_id,
                    thread,
                    json!({"kind":"approval","approval":request["approval"]}),
                ));
            }
            events.push(request);
            return events;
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
            return id.map(|id| self.resolve_approval(&id)).unwrap_or_default();
        }
        if frame["method"] == "opencodex/chat/event" {
            let private = self.private_turns.receive(source_id, &frame["params"]);
            if frame["params"]["kind"] == "thread.tokenUsageUpdated" {
                return vec![json!({"type":"native.usage.token","sourceId":source_id,
                    "private":private,"payload":frame["params"]["payload"]})];
            }
            if private {
                return Vec::new();
            }
            let mut events = native_chat_mapping::events(source_id, &frame["params"]);
            if let Some((thread, change)) = self.active_turns.observe(source_id, &frame["params"]) {
                for event in &mut events {
                    event["liveProjected"] = json!(true);
                }
                events.push(self.thread_streams.record(source_id, thread, change));
            }
            return events;
        }
        if frame["method"] == "opencodex/source/event" {
            let kind = frame["params"]["kind"].as_str().unwrap_or_default();
            let event = &frame["params"]["payload"];
            if kind == "account.rateLimitsUpdated" {
                return vec![json!({"type":"native.usage.rate","sourceId":source_id,
                    "spark":self.private_turns.spark_active(source_id),"payload":event})];
            }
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
                .is_some_and(|pending| pending.source_id == source_id)
            && let Some(pending) = self.pending.remove(&id)
        {
            return self.complete(pending, rpc_result(frame));
        }
        Vec::new()
    }

    /// Determines whether the source's notification belongs to a private task conversation.
    pub fn private_notification(&self, source: &str, frame: &Value) -> bool {
        let payload = if frame["method"] == "opencodex/chat/event" {
            &frame["params"]["payload"]
        } else {
            &frame["params"]
        };
        payload["threadId"]
            .as_str()
            .or_else(|| payload["thread"]["id"].as_str())
            .is_some_and(|thread| self.private_turns.contains(source, thread))
    }

    /// Confirms a task still holds the initialized generation that owns its resources.
    fn current_generation(&self, source_id: &str, generation: u64) -> bool {
        self.instances
            .get(source_id)
            .is_some_and(|instance| instance.ready && instance.generation == generation)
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
        if instance.updating {
            answer(reply, Err(updating_error()));
            return;
        }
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
            result["codexUserAgent"] = frame["result"]["codexUserAgent"].clone();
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
        generation: u64,
        (method, params): (&str, Value),
        pending: PendingRpc,
    ) -> Vec<Value> {
        if !self.current_generation(&pending.source_id, generation) {
            return self.complete(pending, Err(disconnected("The Codex session has changed.")));
        }
        self.next_id += 1;
        let id = self.next_id;
        let mut frame = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if !params.is_null() {
            frame["params"] = params;
        }
        match codex.send(&pending.source_id, &frame) {
            Ok(()) => {
                self.pending.insert(id, pending);
                Vec::new()
            }
            Err(error) => self.complete(pending, Err(error)),
        }
    }

    /// Applies a confirmed acknowledgement before releasing its caller.
    fn complete(&mut self, pending: PendingRpc, result: io::Result<Value>) -> Vec<Value> {
        let mut events = Vec::new();
        let result = match (pending.effect, result) {
            (RpcEffect::StartRun(id), Err(error)) => {
                events.extend(self.runs.failed(&id, &error.to_string()));
                Err(error)
            }
            (RpcEffect::StopRun(_), Ok(_)) => Ok(json!({"ok":true})),
            (RpcEffect::StopRun(id), Err(error)) => {
                if error
                    .to_string()
                    .contains(&format!("no active process for process handle \"{id}\""))
                {
                    events.extend(self.runs.failed(
                        &id, "Codex app-server no longer manages this process; its exit status is unknown.",
                    ));
                    Ok(json!({"ok":true}))
                } else {
                    self.runs.cancel_stop(&id);
                    Err(error)
                }
            }
            (_, result) => result,
        };
        answer(pending.reply, result);
        events
    }

    /// Closes an application session and fails its callers before another generation can replace it.
    fn stop(
        &mut self,
        codex: &mut CodexSessions,
        source_id: &str,
        mode: StopMode,
        events: &mut Vec<Value>,
    ) -> io::Result<()> {
        if self
            .instances
            .get(source_id)
            .is_some_and(|instance| instance.updating)
        {
            return Err(updating_error());
        }
        if !self.owns(source_id) && codex.contains(source_id) {
            return Err(invalid("This source belongs to a raw Codex session."));
        }
        let updating = matches!(mode, StopMode::Update);
        let opening = self
            .instances
            .get(source_id)
            .is_some_and(|instance| !instance.opening.is_empty());
        if !matches!(mode, StopMode::Manual { force: true })
            && (codex.source_has_active_turns(source_id)
                || (updating && opening)
                || self.runs.busy(source_id)
                || self.private_turns.busy(source_id)
                || self.processes.keys().any(|(source, _)| source == source_id)
                || self
                    .pending
                    .values()
                    .any(|pending| pending.source_id == source_id)
                || self
                    .approvals
                    .values()
                    .any(|approval| approval.source_id == source_id))
        {
            return Err(invalid(if updating {
                "SOURCE_BUSY: Wait for this source's work to finish before updating Codex."
            } else {
                "The Codex source is busy."
            }));
        }
        let result = codex.close(source_id);
        let instance = self.instances.entry(source_id.to_owned()).or_default();
        if updating {
            instance.updating = result.is_ok();
        } else {
            instance.manually_stopped = true;
        }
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
        self.pending.retain(|_, pending| {
            if pending.source_id != source_id {
                return true;
            }
            let _ = pending.reply.send(Err(disconnected(message)));
            false
        });
        self.processes.retain(|(source, _), (reply, _)| {
            if source != source_id {
                return true;
            }
            let _ = reply.send(Err(disconnected(message)));
            false
        });
        self.private_turns.disconnect(source_id, message);
        self.active_turns.retire(source_id);
        self.thread_streams.retire(source_id);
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
        let title = details["command"]
            .as_str()
            .or(details["grantRoot"].as_str())
            .unwrap_or(match kind {
                "permissions" => "Permissions requested",
                _ => "Approval required",
            });
        let view = json!({
            "id": id, "sourceId": source_id, "threadId": details["threadId"], "kind": kind,
            "title": title, "body": details.to_string(), "reason": details["reason"],
            "command": details["command"], "cwd": details["cwd"], "grantRoot": details["grantRoot"],
            "permissions": details["permissions"], "choices": choices,
        });
        self.approvals.insert(
            id,
            PendingApproval {
                source_id: source_id.to_owned(),
                wire_id: frame["id"].clone(),
                choices,
                view: view.clone(),
            },
        );
        Some(json!({"type":"approval.requested","approval":view}))
    }

    /// Reads the turn and pending approvals together at one point in the source event stream.
    pub(crate) fn active_turn_snapshot(&mut self, source: &str, thread: &str) -> Value {
        let turn = self.active_turns.snapshot(source, thread);
        let approvals: Vec<_> = self
            .approvals
            .values()
            .filter(|pending| pending.source_id == source && pending.view["threadId"] == thread)
            .map(|pending| &pending.view)
            .collect();
        let mut snapshot = json!({"turn":turn,"pendingApprovals":approvals});
        self.thread_streams.snapshot(source, thread, &mut snapshot);
        snapshot
    }

    /// Invalidates the replay log when a confirmed edit changes the history beneath it.
    pub(crate) fn invalidate_thread_stream(&mut self, source: &str, thread: &str) {
        self.thread_streams.invalidate(source, thread);
    }

    /// Retires a live approval and keeps its resolution in the owning conversation's replay.
    fn resolve_approval(&mut self, id: &str) -> Vec<Value> {
        let Some(pending) = self.approvals.remove(id) else {
            return Vec::new();
        };
        let mut events = vec![approval_resolved(id)];
        if let Some(thread) = pending.view["threadId"].as_str() {
            events.push(self.thread_streams.record(
                &pending.source_id,
                thread,
                json!({"kind":"approvalResolved","approvalId":id}),
            ));
        }
        events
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
        Ok(())
    }

    /// Reports instance state without probing an unrelated source.
    fn snapshot(&self, source_id: &str) -> Value {
        let instance = self.instances.get(source_id);
        let phase = match instance {
            Some(instance) if instance.updating => "updating",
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

/// Keeps lifecycle operations from interfering with the source's in-flight update.
fn updating_error() -> io::Error {
    invalid("SOURCE_UPDATING: Wait for this source's Codex update to finish.")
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

#[derive(Debug)]
struct RpcRejection {
    code: Option<i64>,
    message: String,
}

impl std::fmt::Display for RpcRejection {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str(&self.message)
    }
}

impl std::error::Error for RpcRejection {}

/// Recognizes explicit protocol validation errors that preclude dispatch.
pub(crate) fn definitive_rejection(error: &io::Error) -> bool {
    error
        .get_ref()
        .and_then(|error| error.downcast_ref::<RpcRejection>())
        .is_some_and(|error| matches!(error.code, Some(-32602..=-32600)))
}

/// Keeps engine rejection distinct from an unknown outcome after disconnection.
fn rpc_result(frame: &Value) -> io::Result<Value> {
    if let Some(error) = frame.get("error") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            RpcRejection {
                code: error["code"].as_i64(),
                message: error["message"]
                    .as_str()
                    .unwrap_or("Codex rejected the request.")
                    .to_owned(),
            },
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
