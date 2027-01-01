use std::ffi::OsString;
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::application_catalog::{self, Source};
use crate::application_codex::{CodexSessions, SessionKey};
use crate::application_host::HostDialogs;
use crate::application_wire::{
    Endpoint, Incoming, invalid, receive, reply_to_io, request_id, response, send, send_event,
    spawn_reader, spawn_source_reader,
};
use crate::application_worker::ApplicationWorker;
use crate::cache_profile;
use crate::cache_queue::{CacheError, CacheQueue, Operation};
use crate::emoji_catalog::EmojiCatalog;
use crate::json_file::JsonFile;
use crate::managed_codex::ManagedCodex;
use crate::native_logs;
use crate::native_runtime::{self, NativeRuntime};
use crate::native_sessions::{NativeCall, NativeSessions};
use crate::native_traces;
use crate::profile_settings;

const PROTOCOL_VERSION: u64 = 1;
const WORKSPACE_POLL_INTERVAL: Duration = Duration::from_secs(5);
const LOG_RETENTION_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Opens the application protocol with optional compatibility services.
pub(crate) fn serve(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let worker = ApplicationWorker::from_args(args)?;
    let (incoming, messages) = mpsc::sync_channel(16);
    spawn_reader(Endpoint::Desktop, incoming.clone(), || io::stdin().lock())?;
    let Some(open) = receive(&messages, None)?.message? else {
        return Ok(());
    };
    let mut desktop = io::stdout().lock();
    let id = request_id(&open)?;
    let mut session = match ApplicationSession::open(open, worker, incoming.clone()) {
        Ok(session) => session,
        Err(error) => {
            send(&mut desktop, &response(id, Err(&error.to_string())))?;
            return Err(error);
        }
    };
    let logs = (!session.worker.configured()).then(|| {
        native_logs::Store::new(
            session.cache_available,
            native_logs::Policies::from_settings(&session.current_settings),
        )
    });
    let (cache, cache_thread) = CacheQueue::start(
        session.cache_path.clone(),
        logs,
        move |id, request, result| {
            incoming
                .send(Incoming {
                    endpoint: Endpoint::Cache,
                    message: Ok(Some(cache_result(id, request, result))),
                })
                .is_ok()
        },
    )?;
    send(
        &mut desktop,
        &response(id, Ok(Some(session.current_settings.clone()))),
    )?;
    let routed = session.route(&messages, &mut desktop, &cache);
    session.native_runtime.cancel_dictation();
    drop(cache);
    drop(messages);
    session.native_runtime.debugger().close();
    let stopped = thread::scope(|scope| {
        let managed = scope.spawn(|| session.managed_codex.stop());
        let codex = scope.spawn(|| session.codex.stop());
        let worker_stopped = session.worker.stop();
        let codex_stopped = codex
            .join()
            .map_err(|_| io::Error::other("Codex shutdown failed."))?;
        let managed_stopped = managed
            .join()
            .map_err(|_| io::Error::other("Desktop Codex shutdown failed."))?;
        worker_stopped.and(codex_stopped).and(managed_stopped)
    });
    drop(session.native_sessions);
    let cache_stopped = cache_thread
        .join()
        .map_err(|_| io::Error::other("The application cache queue failed."));
    let tasks_stopped = session.native_runtime.join();
    routed.and(stopped).and(cache_stopped).and(tasks_stopped)
}

/// Owns data paths selected during the trusted desktop handshake.
struct ApplicationSession {
    open_frame: Value,
    worker: ApplicationWorker,
    codex: CodexSessions,
    managed_codex: ManagedCodex,
    native_runtime: NativeRuntime,
    remote_access: Option<std::sync::Arc<crate::native_remote_access::RemoteAccess>>,
    native_sessions: NativeSessions,
    traces: native_traces::Store,
    incoming: SyncSender<Incoming>,
    settings: JsonFile,
    current_settings: Value,
    cache_path: PathBuf,
    cache_available: bool,
    worker_cache_available: bool,
    emoji_catalog: EmojiCatalog,
    dialogs: HostDialogs,
}

impl ApplicationSession {
    /// Restores old settings before opening the application's current backend.
    fn open(
        mut frame: Value,
        worker: ApplicationWorker,
        incoming: SyncSender<Incoming>,
    ) -> io::Result<Self> {
        if frame["kind"] != "request"
            || frame["method"] != "open"
            || frame["params"]["protocolVersion"].as_u64() != Some(PROTOCOL_VERSION)
        {
            return Err(invalid(
                "Expected a compatible desktop backend open request.",
            ));
        }
        if frame["params"]["nativeStartup"] == true && worker.configured() {
            return Err(invalid(
                "Rust backend startup rejects compatibility worker arguments.",
            ));
        }
        let directory = frame["params"]["userDataPath"]
            .as_str()
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| invalid("Expected an absolute application data path."))?;
        let settings = JsonFile::new(directory, "settings.json");
        let cache_available = cache_profile::prepare(directory, !worker.configured())
            .unwrap_or_else(|error| {
                eprintln!("SQLite cache unavailable: {error}");
                false
            });
        let mut current_settings = profile_settings::load(settings.read());
        let cache_path = cache_profile::path(directory);
        if !worker.configured() && cache_available {
            profile_settings::resolve_default_source(&mut current_settings, &cache_path);
            if frame["params"]["nativeStartup"] == true
                && current_settings["defaultWorkspaceRootInitialized"] != true
            {
                match crate::workspace_root_settings::initialize(&settings, directory, &cache_path)
                {
                    Ok(initialized) => current_settings = initialized,
                    Err(error) => eprintln!("Unable to initialize workspace storage: {error}"),
                }
            }
        }
        let emoji_catalog = EmojiCatalog::new(directory);
        let remote_access = if !worker.configured() && frame["params"]["nativeStartup"] == true {
            match crate::native_remote_access::RemoteAccess::open(directory, incoming.clone()) {
                Ok(remote) => Some(std::sync::Arc::new(remote)),
                Err(error) => {
                    eprintln!("Remote access unavailable: {error}");
                    None
                }
            }
        } else {
            None
        };
        frame["params"]["daemonPath"] = json!(std::env::current_exe()?);
        Ok(Self {
            settings,
            current_settings,
            cache_path,
            cache_available,
            worker_cache_available: false,
            emoji_catalog,
            dialogs: HostDialogs::new(),
            open_frame: frame,
            worker,
            codex: CodexSessions::default(),
            managed_codex: ManagedCodex::default(),
            native_runtime: NativeRuntime::default(),
            remote_access,
            native_sessions: NativeSessions::default(),
            traces: native_traces::Store::default(),
            incoming,
        })
    }

    /// Routes both directions so the worker can ask the desktop for native UI effects.
    fn route(
        &mut self,
        messages: &Receiver<Incoming>,
        mut desktop: impl Write,
        cache: &CacheQueue,
    ) -> io::Result<()> {
        let maintain_workspaces = !self.worker.configured() && self.cache_available;
        let mut next_maintenance = Instant::now() + WORKSPACE_POLL_INTERVAL;
        let mut next_log_retention = Instant::now() + LOG_RETENTION_INTERVAL;
        loop {
            let incoming = if maintain_workspaces {
                let now = Instant::now();
                if now >= next_maintenance {
                    let context = self.native_context();
                    self.native_runtime.maintain_workspaces(context)?;
                    next_maintenance = now + WORKSPACE_POLL_INTERVAL;
                    if now >= next_log_retention {
                        self.maintain_logs(cache);
                        next_log_retention = now + LOG_RETENTION_INTERVAL;
                    }
                }
                match messages.recv_timeout(next_maintenance.saturating_duration_since(now)) {
                    Ok(incoming) => incoming,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(invalid("Desktop backend pipes closed."));
                    }
                }
            } else {
                receive(messages, self.worker.deadline())?
            };
            match (incoming.endpoint, incoming.message) {
                (Endpoint::Codex(key), frame) => {
                    self.route_codex(key, frame, &mut desktop, cache)?
                }
                (Endpoint::CodexStderr(key), line) => {
                    if self.codex.current(&key)
                        && let Ok(Some(line)) = line
                        && let Some(message) = line.as_str()
                    {
                        eprint!("{message}");
                        self.observe_project_trust(&key.source_id, message, &mut desktop)?;
                    }
                }
                (Endpoint::ManagedCodex { handle, stderr }, frame) => {
                    self.route_managed_codex(&handle, stderr, frame)?
                }
                (Endpoint::ManagedCodexWrite(id), result) => {
                    self.send_managed_reply(id, result.map(|_| ()))?
                }
                (Endpoint::NativeCall(call), _) => self.native_call(*call, &mut desktop)?,
                (Endpoint::RemoteChat(call), _) => {
                    let context = self.native_context();
                    self.native_runtime.submit_remote_read(context, *call);
                }
                (Endpoint::NativeOutput, Ok(Some(frame))) => {
                    self.route_native_output(frame, &mut desktop, cache)?
                }
                (Endpoint::NativeOutput, Ok(None)) => {
                    return Err(invalid("Missing native application frame."));
                }
                (Endpoint::Desktop, Ok(None)) => return Ok(()),
                (Endpoint::Worker, Ok(None)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "The backend worker disconnected.",
                    ));
                }
                (Endpoint::Cache, Ok(None)) => {
                    return Err(invalid("The application cache queue disconnected."));
                }
                (Endpoint::Desktop, Ok(Some(frame))) => {
                    self.route_desktop(frame, &mut desktop, cache)?
                }
                (Endpoint::Worker, Ok(Some(frame))) => {
                    self.route_worker(frame, &mut desktop, cache)?
                }
                (Endpoint::Cache, Ok(Some(frame))) => {
                    self.send_cache_result(&mut desktop, frame)?
                }
                (_, Err(error)) => return Err(error),
            }
        }
    }

    /// Services native application calls and forwards remaining UI requests.
    fn route_desktop(
        &mut self,
        mut frame: Value,
        mut desktop: impl Write,
        cache: &CacheQueue,
    ) -> io::Result<()> {
        let id = request_id(&frame)?;
        if frame["kind"] == "response" {
            if HostDialogs::owns(id) {
                if let Some(mut reply) = self.dialogs.complete(id, frame) {
                    if let Some(project) = reply
                        .as_object_mut()
                        .and_then(|frame| frame.remove("selectedProject"))
                    {
                        return self.submit_native(request_id(&reply)?, project, desktop);
                    }
                    return send(desktop, &reply);
                }
                return Ok(());
            }
            return self.worker.send(&frame);
        }
        if frame["kind"] != "request" {
            return Err(invalid("Expected a desktop request or host reply."));
        }
        match frame["method"].as_str() {
            Some("request") => match frame["params"]["type"].as_str() {
                Some("projects.pickDirectory") if !self.worker.configured() => {
                    let source_id = frame["params"]["sourceId"].as_str();
                    let source = match application_catalog::Source::select(
                        &self.cache_path,
                        source_id,
                        &self.current_settings,
                    ) {
                        Ok(source) => source,
                        Err(error) => return reply_to_io(desktop, id, Err(error)),
                    };
                    if source.is_remote() {
                        let message = if source.kind == "custom" {
                            "Enter a path on the selected source to open its project."
                        } else {
                            "Enter a path on the WSL or SSH source to open its project."
                        };
                        return send(desktop, &response(id, Err(message)));
                    }
                    match self.dialogs.open_project(id, &frame["params"]) {
                        Ok(dialog) => send(desktop, &dialog),
                        Err(error) => send(desktop, &response(id, Err(error))),
                    }
                }
                Some("settings.get") if !self.worker.configured() => {
                    reply_to_io(desktop, id, self.read_native_settings().map(Some))
                }
                Some("settings.get") => send(
                    desktop,
                    &response(id, Ok(Some(self.current_settings.clone()))),
                ),
                Some("settings.update")
                    if !self.worker.started()
                        && (!self.worker.configured()
                            || !profile_settings::requires_worker(&frame["params"]["patch"])) =>
                {
                    let patch = &frame["params"]["patch"];
                    let result = self.update_settings(patch);
                    if !self.worker.configured()
                        && result.is_ok()
                        && patch.get("logPolicies").is_some()
                    {
                        self.maintain_logs(cache);
                    }
                    reply_to_io(desktop, id, result)
                }
                Some("app.bootstrap" | "sources.list")
                    if !self.worker.configured()
                        && self.open_frame["params"]["nativeStartup"] == true =>
                {
                    self.submit_native(id, frame["params"].take(), desktop)
                }
                Some("app.bootstrap" | "projects.list" | "sources.list")
                    if !self.worker.configured() =>
                {
                    self.read_catalog(&frame, desktop)
                }
                Some("threads.eventLog.read" | "threads.turnDiagnostic.read")
                    if !self.worker.configured() =>
                {
                    let trace = self.traces.read(
                        &frame["params"],
                        self.current_settings["developerMode"] == true,
                    );
                    send(desktop, &response(id, Ok(Some(trace))))
                }
                Some("usage.history.read")
                    if !self.worker.configured() && !self.cache_available =>
                {
                    reply_to_io(
                        desktop,
                        id,
                        crate::native_usage::history_without_cache(&frame["params"]).map(Some),
                    )
                }
                Some("dictation.transcribe") if !self.worker.configured() => {
                    self.submit_dictation(id, frame["params"]["input"].take(), true, desktop)
                }
                Some("dictation.cancel") if !self.worker.configured() => {
                    let session_id = frame["params"]["sessionId"].as_str();
                    self.cancel_dictation(id, session_id, desktop)
                }
                Some(
                    "dictation.models.install"
                    | "dictation.models.remove"
                    | "dictation.models.state",
                ) if !self.worker.configured() => {
                    let context = self.native_context();
                    match self
                        .native_runtime
                        .submit_dictation_model(id, &frame["params"], context)
                    {
                        Ok(()) => Ok(()),
                        Err(error) => reply_to_io(desktop, id, Err(error)),
                    }
                }
                Some("dictation.models.cancel") if !self.worker.configured() => {
                    if self
                        .native_runtime
                        .request_model_cancel(id, self.incoming.clone())
                    {
                        Ok(())
                    } else {
                        send(desktop, &response(id, Ok(None)))
                    }
                }
                Some(method)
                    if !self.worker.configured()
                        && crate::native_host_actions::supports(method) =>
                {
                    match crate::native_host_actions::plan(
                        &self.native_context(),
                        &frame["params"],
                        method,
                    ) {
                        Ok(Some(host)) => match self.dialogs.open_target(id, host) {
                            Ok(request) => send(desktop, &request),
                            Err(message) => send(desktop, &response(id, Err(message))),
                        },
                        Ok(None) => send(desktop, &response(id, Ok(Some(json!({"ok":true}))))),
                        Err(error) => reply_to_io(desktop, id, Err(error)),
                    }
                }
                Some("emojiCatalog.get") => {
                    send(desktop, &response(id, Ok(Some(self.emoji_catalog.read()))))
                }
                Some("emojiCatalog.update") => reply_to_io(
                    desktop,
                    id,
                    self.emoji_catalog
                        .update(&frame["params"]["overrides"])
                        .map(Some),
                ),
                Some(request) => {
                    if !self.worker.configured()
                        && let Some(operation) = native_logs::Operation::for_request(request)
                    {
                        return match self.submit_logs(cache, id, operation, frame["params"].take())
                        {
                            Ok(()) => Ok(()),
                            Err(message) => send(desktop, &response(id, Err(message))),
                        };
                    }
                    if !self.worker.configured() && native_runtime::supports(request) {
                        return self.submit_native(id, frame["params"].take(), desktop);
                    }
                    if let Some(operation) = Operation::for_request(request) {
                        if !self.cache_available {
                            if self.worker.configured()
                                && (!self.worker.ready() || self.worker_cache_available)
                            {
                                return self.forward(frame, desktop);
                            }
                            if !self.worker.configured() {
                                return send(
                                    desktop,
                                    &response(
                                        id,
                                        Err(
                                            "The SQLite profile must be prepared before using the application cache.",
                                        ),
                                    ),
                                );
                            }
                            let result =
                                cache_result(id, frame["params"].take(), operation.without_cache());
                            return self.send_cache_result(desktop, result);
                        }
                        return match cache.submit(id, operation, frame["params"].take()) {
                            Ok(()) => Ok(()),
                            Err(message) => send(desktop, &response(id, Err(message))),
                        };
                    }
                    match self.dialogs.open(id, request) {
                        Ok(Some(dialog)) => send(desktop, &dialog),
                        Ok(None) => self.forward(frame, desktop),
                        Err(message) => send(desktop, &response(id, Err(message))),
                    }
                }
                None => send(
                    desktop,
                    &response(id, Err("Expected an OpenCodexUI request type.")),
                ),
            },
            Some("activity") if !self.worker.started() => send(
                desktop,
                &response(
                    id,
                    Ok(Some(
                        json!({ "hasActiveTurns": self.codex.has_active_turns(),
                            "hasActiveDebugger": self.native_runtime.debugger().is_active() }),
                    )),
                ),
            ),
            Some("renderer.reset") if !self.worker.started() => {
                self.native_runtime.clear_file_previews();
                self.native_runtime.cancel_dictation();
                send(desktop, &response(id, Ok(None)))
            }
            Some("dictation.transcribe") if !self.worker.configured() => {
                self.submit_dictation(id, frame["params"].take(), false, desktop)
            }
            Some("dictation.cancel") if !self.worker.started() => {
                self.cancel_dictation(id, frame["params"].as_str(), desktop)
            }
            Some("error.report") if !self.worker.started() => {
                let request = &frame["params"]["request"];
                let message = frame["params"]["message"]
                    .as_str()
                    .unwrap_or("Application request failed.");
                let event = json!({
                    "type": "error", "requestType": request["type"], "message": message,
                });
                if !self.worker.configured() {
                    self.record_log_error(cache, &event);
                }
                send_event(&mut desktop, event)?;
                send(desktop, &response(id, Ok(None)))
            }
            Some(
                "activity"
                | "renderer.reset"
                | "error.report"
                | "dictation.transcribe"
                | "dictation.cancel",
            ) => self.forward(frame, desktop),
            Some("codex.session.open" | "codex.session.send" | "codex.session.close")
                if !self.worker.configured() =>
            {
                let result = self.request_codex(&frame);
                reply_to_io(desktop, id, result)
            }
            _ => send(
                desktop,
                &response(id, Err("Unknown desktop backend method.")),
            ),
        }
    }

    /// Captures internal dispatch records and forwards only public native events.
    fn route_native_output(
        &mut self,
        mut frame: Value,
        mut desktop: impl Write,
        cache: &CacheQueue,
    ) -> io::Result<()> {
        if frame["notice"]["type"] != "event" {
            return send(desktop, &frame);
        }
        let event = frame["notice"]["event"].take();
        let developer = self.current_settings["developerMode"] == true;
        match event["type"].as_str() {
            Some("native.trace.request") => {
                for update in self.traces.requested(&event, developer) {
                    send_event(&mut desktop, update)?;
                }
                Ok(())
            }
            Some("native.trace.response") => {
                if let Some(update) = self.traces.responded(&event, developer) {
                    send_event(&mut desktop, update)?;
                }
                Ok(())
            }
            Some("native.logs.error") => {
                self.record_log_error(cache, &event);
                Ok(())
            }
            Some("error") => {
                self.record_log_error(cache, &event);
                self.publish_native_event(desktop, event)
            }
            _ => self.publish_native_event(desktop, event),
        }
    }

    /// Publishes live trace updates immediately before the associated renderer event.
    fn publish_native_event(&mut self, mut desktop: impl Write, mut event: Value) -> io::Result<()> {
        if matches!(event["type"].as_str(), Some("thread.deleted" | "thread.recovery.started"))
            && let Some(source) = event["sourceId"].as_str()
            && let Some(thread) = event["threadId"].as_str()
        {
            self.native_sessions.invalidate_thread_stream(source, thread);
        }
        if !self.worker.configured()
            && event["type"] == "thread.opened"
            && let Some(source) = event["thread"]["sourceId"].as_str()
            && let Some(thread) = event["thread"]["id"].as_str()
        {
            if event["historyReplaced"] == true {
                self.native_sessions.invalidate_thread_stream(source, thread);
            }
            // Read the live projection at publication time, after the history worker has replied.
            event["activeSnapshot"] = self.native_sessions.active_turn_snapshot(source, thread);
            if let Some(fields) = event.as_object_mut() {
                fields.remove("historyReplaced");
            }
        }
        for update in self
            .traces
            .backend(&event, self.current_settings["developerMode"] == true)
        {
            send_event(&mut desktop, update)?;
        }
        send_event(desktop, event)
    }

    /// Keeps native session entries and SQLite writes in one ordered cache lane.
    fn submit_logs(
        &self,
        cache: &CacheQueue,
        id: u64,
        operation: native_logs::Operation,
        request: Value,
    ) -> Result<(), &'static str> {
        let policies = native_logs::Policies::from_settings(&self.current_settings);
        cache.submit(id, Operation::Logs(operation, Some(policies)), request)
    }

    /// Reapplies saved retention policies after a settings update and during maintenance.
    fn maintain_logs(&self, cache: &CacheQueue) {
        if let Err(message) = self.submit_logs(
            cache,
            0,
            native_logs::Operation::Maintain,
            json!({"type":"native.logs.maintain"}),
        ) {
            eprintln!("Application log maintenance unavailable: {message}");
        }
    }

    /// Persists an error with its routing context, without copying the failed request's payload.
    fn record_log_error(&self, cache: &CacheQueue, event: &Value) {
        let Some(message) = event["message"].as_str() else {
            return;
        };
        let details = json!({"requestType":event["requestType"],"sourceId":event["sourceId"],
            "threadId":event["threadId"],"turnId":event["turnId"]});
        if let Err(error) = self.submit_logs(cache, 0, native_logs::Operation::Create,
            json!({"type":"native.logs.error","logType":"error","message":message,"details":details}))
        {
            eprintln!("Application error log unavailable: {error}");
        }
    }

    /// Runs requests against the native profile without introducing an implicit compatibility worker.
    fn submit_native(&mut self, id: u64, request: Value, desktop: impl Write) -> io::Result<()> {
        let context = self.native_context();
        let method = request["type"].as_str().unwrap_or_default();
        let readiness = if crate::native_docker::supports(method) || crate::native_remote_access::supports(method) {
            Ok(())
        } else {
            self.require_cache()
        };
        match readiness.and_then(|()| self.native_runtime.submit(id, request, context)) {
            Ok(()) => Ok(()),
            Err(error) => send(desktop, &response(id, Err(&error.to_string()))),
        }
    }

    /// Reserves an isolated recording before the relay can accept a subsequent cancellation.
    fn submit_dictation(
        &mut self,
        id: u64,
        input: Value,
        public_reply: bool,
        desktop: impl Write,
    ) -> io::Result<()> {
        let context = self.native_context();
        let readiness = if input["backend"] == "local" {
            Ok(())
        } else {
            self.require_cache()
        };
        match readiness.and_then(|()| {
            self.native_runtime
                .submit_dictation(id, input, public_reply, context)
        }) {
            Ok(()) => Ok(()),
            Err(error) => send(desktop, &response(id, Err(&error.to_string()))),
        }
    }

    /// Cancels only the recording identified by the caller.
    fn cancel_dictation(
        &self,
        id: u64,
        session_id: Option<&str>,
        desktop: impl Write,
    ) -> io::Result<()> {
        if let Some(session_id) = session_id
            && self
                .native_runtime
                .request_dictation_cancel(session_id, id, self.incoming.clone())
        {
            return Ok(());
        }
        send(desktop, &response(id, Ok(None)))
    }

    /// Captures the current profile for native request and maintenance tasks.
    fn native_context(&self) -> native_runtime::Context {
        native_runtime::Context {
            cache: self.cache_path.clone(),
            settings: self.current_settings.clone(),
            options: self.open_frame["params"].clone(),
            incoming: self.incoming.clone(),
            debugger: self.native_runtime.debugger(),
            histories: self.native_runtime.histories(),
            file_indexes: self.native_runtime.file_indexes(),
            plugin_catalogs: self.native_runtime.plugin_catalogs(),
            source_file_helpers: self.native_runtime.source_file_helpers(),
            source_installations: self.native_runtime.source_installations(),
            previews: self.native_runtime.file_previews(),
            project_rules: self.native_runtime.project_rules(),
            project_trust: self.native_runtime.project_trust(),
            remote_access: self.remote_access.clone(),
            stopping: self.native_runtime.shutdown_signal(),
        }
    }

    /// Routes a native application call to the existing session owner and publishes state changes.
    fn native_call(&mut self, call: NativeCall, mut desktop: impl Write) -> io::Result<()> {
        let events = self
            .native_sessions
            .command(call, &mut self.codex, |codex, source| {
                codex
                    .open(
                        source,
                        &self.current_settings,
                        "OpenCodexUI",
                        &self.open_frame["params"]["appVersion"],
                        Some(self.incoming.clone()),
                        |key, output| {
                            spawn_reader(Endpoint::Codex(key), self.incoming.clone(), move || {
                                BufReader::new(output)
                            })
                        },
                    )
                    .map(|_| ())
            });
        for event in events {
            self.publish_native_event(&mut desktop, event)?;
        }
        Ok(())
    }

    /// Reads the standalone catalogue and publishes the cached startup state.
    fn read_catalog(&self, frame: &Value, mut desktop: impl Write) -> io::Result<()> {
        let id = request_id(frame)?;
        let result = self
            .require_cache()
            .and_then(|()| match frame["params"]["type"].as_str() {
                Some("projects.list") => {
                    let projects = application_catalog::projects(&self.cache_path)?;
                    send_event(
                        &mut desktop,
                        json!({ "type": "projects.updated", "projects": projects }),
                    )?;
                    Ok(projects)
                }
                Some("sources.list") => {
                    application_catalog::sources(&self.cache_path, &self.current_settings)
                }
                _ => {
                    let events = application_catalog::bootstrap(
                        &self.cache_path,
                        &self.current_settings,
                        &self.open_frame["params"],
                    )?;
                    for event in events {
                        send_event(&mut desktop, event)?;
                    }
                    Ok(json!({ "ok": true }))
                }
            });
        reply_to_io(desktop, id, result.map(Some))
    }

    /// Handles source-scoped session commands on a standalone connection.
    fn request_codex(&mut self, frame: &Value) -> io::Result<Option<Value>> {
        let params = &frame["params"];
        if frame["method"] == "codex.session.open" {
            self.require_cache()?;
            let requested = match &params["sourceId"] {
                Value::Null => None,
                Value::String(id) if !id.is_empty() => Some(id.as_str()),
                _ => return Err(invalid("Expected a Codex source ID.")),
            };
            let source = Source::select(&self.cache_path, requested, &self.current_settings)?;
            let _update = crate::native_worktree_activity::source_update_guard(
                &self.cache_path,
                &source.id,
                false,
            )?;
            return self
                .codex
                .open(
                    &source,
                    &self.current_settings,
                    "OpenCodexUI",
                    &self.open_frame["params"]["appVersion"],
                    None,
                    |key, output| {
                        spawn_reader(Endpoint::Codex(key), self.incoming.clone(), move || {
                            BufReader::new(output)
                        })
                    },
                )
                .map(Some);
        }
        let source_id = params["sourceId"]
            .as_str()
            .ok_or_else(|| invalid("Expected a Codex source ID."))?;
        if self.native_sessions.owns(source_id) {
            return Err(invalid("This source belongs to the application runtime."));
        }
        if frame["method"] == "codex.session.send" {
            self.codex.send(source_id, &params["frame"])?;
        } else {
            self.codex.close(source_id)?;
        }
        Ok(None)
    }

    /// Forwards engine frames only from the active session of the selected source.
    fn route_codex(
        &mut self,
        key: SessionKey,
        frame: io::Result<Option<Value>>,
        mut desktop: impl Write,
        cache: &CacheQueue,
    ) -> io::Result<()> {
        let native = self.native_sessions.owns(&key.source_id);
        let notice = match frame {
            Ok(Some(frame)) if native => {
                if self.codex.receive(&key, &frame) {
                    if !self
                        .native_sessions
                        .private_notification(&key.source_id, &frame)
                    {
                        for update in self.traces.raw(
                            &key.source_id,
                            &frame,
                            self.current_settings["developerMode"] == true,
                        ) {
                            send_event(&mut desktop, update)?;
                        }
                    }
                    if frame["method"] == "configWarning" {
                        let params = &frame["params"];
                        let message = format!(
                            "{}\n{}",
                            params["summary"].as_str().unwrap_or_default(),
                            params["details"].as_str().unwrap_or_default()
                        );
                        self.observe_project_trust(&key.source_id, &message, &mut desktop)?;
                    }
                    if self.cache_available
                        && let Some(evidence) =
                            crate::native_chat_send::item_observation(&key.source_id, &frame)
                        && let Err(error) = cache.submit(0, Operation::ObserveChatSend, evidence)
                    {
                        eprintln!("Unable to queue chat send confirmation: {error}");
                    }
                    for mut event in
                        self.native_sessions
                            .receive(&key.source_id, &frame, &mut self.codex)
                    {
                        if matches!(
                            event["type"].as_str(),
                            Some("native.usage.rate" | "native.usage.token")
                        ) {
                            if event["type"] == "native.usage.token"
                                && let Some(settings) = self.traces.usage_execution(&event)
                            {
                                event["requested"] = settings.clone();
                            }
                            if self.cache_available
                                && let Err(error) = cache.submit(0, Operation::ObserveUsage, event)
                            {
                                eprintln!("Usage history update unavailable: {error}");
                            }
                            continue;
                        }
                        if event["type"] == "turn.completed" {
                            if let Some(message) = event["errorMessage"]
                                .as_str()
                                .filter(|message| !message.is_empty())
                            {
                                self.record_log_error(
                                    cache,
                                    &json!({"message":message,"sourceId":key.source_id,
                                    "threadId":event["threadId"],"turnId":event["turnId"]}),
                                );
                            }
                            if self.open_frame["params"]["nativeStartup"] == true
                                && let Err(error) = self
                                    .native_runtime
                                    .refresh_usage(self.native_context(), &key.source_id)
                            {
                                eprintln!("Unable to schedule the usage refresh: {error}");
                            }
                        }
                        if event["type"] == "native.thread.discover" {
                            if self.cache_available
                                && let Err(message) =
                                    cache.submit(0, Operation::DiscoverNativeThread, event)
                            {
                                send_event(
                                    &mut desktop,
                                    json!({"type":"error", "requestType":"threads.subAgents.list", "message":message}),
                                )?;
                            }
                            continue;
                        }
                        if matches!(
                            event["type"].as_str(),
                            Some("turn.started" | "turn.completed")
                        ) && self.cache_available
                        {
                            let observation = json!({"type": "native.turn.observe", "event": event,
                                "turn": frame["params"]["payload"]["turn"]});
                            match cache.submit(0, Operation::ObserveNativeTurn, observation) {
                                Ok(()) if event["type"] == "turn.completed" => continue,
                                Ok(()) => {}
                                Err(message) => send_event(
                                    &mut desktop,
                                    json!({"type": "error", "requestType": "turn.start", "message": message}),
                                )?,
                            }
                        }
                        self.publish_native_event(&mut desktop, event)?;
                    }
                }
                return Ok(());
            }
            Ok(Some(frame)) if self.codex.receive(&key, &frame) => {
                json!({ "type": "codex.frame", "sourceId": key.source_id, "frame": frame })
            }
            Ok(Some(_)) => return Ok(()),
            ended => {
                if !self.codex.disconnected(&key)? {
                    return Ok(());
                }
                if native {
                    self.native_runtime
                        .project_trust()
                        .disconnected(&key.source_id);
                    let message = ended
                        .err()
                        .map(|error| error.to_string())
                        .unwrap_or_else(|| "Codex app-server disconnected.".to_owned());
                    for event in self.native_sessions.disconnected(&key.source_id, &message) {
                        self.publish_native_event(&mut desktop, event)?;
                    }
                    return Ok(());
                }
                json!({
                    "type": "codex.disconnected", "sourceId": key.source_id,
                    "message": ended.err().map(|error| error.to_string()),
                })
            }
        };
        send(desktop, &json!({ "kind": "notice", "notice": notice }))
    }

    /// Emits a structured trust prompt from recognized source diagnostics.
    fn observe_project_trust(
        &self,
        source: &str,
        message: &str,
        desktop: impl Write,
    ) -> io::Result<()> {
        if let Some(event) = self.native_runtime.project_trust().observe(source, message) {
            send_event(desktop, event)?;
        }
        Ok(())
    }

    /// Rejects standalone catalogue reads when a profile needs a historical migration.
    fn require_cache(&self) -> io::Result<()> {
        if !self.cache_available {
            return Err(io::Error::other(
                "The SQLite profile must be prepared by the compatibility backend.",
            ));
        }
        Ok(())
    }

    /// Owns persistence while allowing approved native callbacks and backend notifications.
    fn route_worker(
        &mut self,
        mut frame: Value,
        desktop: impl Write,
        cache: &CacheQueue,
    ) -> io::Result<()> {
        match frame["kind"].as_str() {
            Some("response") if !self.worker.ready() && frame["id"] == self.open_frame["id"] => {
                self.finish_worker_open(frame["result"].take(), frame["ok"] == true, desktop, cache)
            }
            Some("response") => send(desktop, &frame),
            Some("notice") => send(desktop, &frame),
            Some("request") => {
                let id = request_id(&frame)?;
                match frame["method"].as_str() {
                    Some("host.request") if !HostDialogs::owns(id) => send(desktop, &frame),
                    Some("codex.worker.open" | "codex.worker.send" | "codex.worker.close") => {
                        self.request_managed_codex(id, &frame)
                    }
                    Some("catalog.publish") => {
                        if !self.cache_available {
                            return self.worker.send(&response(id, Ok(Some(json!(false)))));
                        }
                        if let Err(message) = cache.submit(
                            id,
                            Operation::PublishCatalog,
                            json!({ "type": "catalog.publish" }),
                        ) {
                            eprintln!("project catalogue startup failed: {message}");
                            return self.worker.send(&response(id, Ok(Some(json!(false)))));
                        }
                        Ok(())
                    }
                    Some("catalog.sources") => {
                        if self.cache_available {
                            match cache.submit(
                                id,
                                Operation::Sources,
                                json!({ "type": "catalog.sources" }),
                            ) {
                                Ok(()) => return Ok(()),
                                Err(message) => {
                                    eprintln!("source catalogue read failed: {message}")
                                }
                            }
                        }
                        self.worker.send(&response(id, Ok(Some(Value::Null))))
                    }
                    Some("settings.save") if frame["params"].is_object() => {
                        let saved = self.save_settings(frame["params"].take()).map(|_| ());
                        let result = match saved {
                            Ok(()) => response(id, Ok(None)),
                            Err(error) => response(id, Err(&error.to_string())),
                        };
                        self.worker.send(&result)
                    }
                    _ => self
                        .worker
                        .send(&response(id, Err("Unknown backend worker request."))),
                }
            }
            _ => Err(invalid("Expected a backend worker message.")),
        }
    }

    /// Services the worker's private process calls without exposing executable launch to the renderer.
    fn request_managed_codex(&mut self, id: u64, frame: &Value) -> io::Result<()> {
        let params = &frame["params"];
        let result = match frame["method"].as_str() {
            Some("codex.worker.open") => {
                let written = self.incoming.clone();
                self.managed_codex.open(
                    params,
                    |handle, stdout, stderr| {
                        spawn_source_reader(
                            handle,
                            false,
                            self.incoming.clone(),
                            BufReader::new(stdout),
                        )?;
                        spawn_source_reader(
                            handle,
                            true,
                            self.incoming.clone(),
                            BufReader::new(stderr),
                        )
                    },
                    move |id, result| {
                        written
                            .send(Incoming {
                                endpoint: Endpoint::ManagedCodexWrite(id),
                                message: result.map(|()| None),
                            })
                            .is_ok()
                    },
                )
            }
            Some("codex.worker.send") => match self.managed_codex.send(id, params) {
                Ok(()) => return Ok(()),
                Err(error) => Err(error),
            },
            _ => self.managed_codex.close(params),
        };
        self.send_managed_reply(id, result)
    }

    /// Reports the result of a command to its originating worker call.
    fn send_managed_reply(&mut self, id: u64, result: io::Result<()>) -> io::Result<()> {
        let reply = match result {
            Ok(()) => response(id, Ok(None)),
            Err(error) => response(id, Err(&error.to_string())),
        };
        self.worker.send(&reply)
    }

    /// Returns relay output to the worker owning the associated JSON-RPC client.
    fn route_managed_codex(
        &mut self,
        handle: &str,
        stderr: bool,
        output: io::Result<Option<Value>>,
    ) -> io::Result<()> {
        if !self.managed_codex.owns(handle) {
            return Ok(());
        }
        let notice = match output {
            Ok(Some(text)) => {
                let event = if stderr { "stderr" } else { "stdout" };
                json!({ "type": "codex.worker", "handle": handle, "event": event, "text": text })
            }
            ended => {
                if let Err(error) = ended {
                    eprintln!("Codex relay output failed: {error}");
                }
                let Some(status) = self.managed_codex.output_closed(handle, stderr)? else {
                    return Ok(());
                };
                json!({ "type": "codex.worker", "handle": handle, "event": "close", "code": status.code() })
            }
        };
        self.worker
            .send(&json!({ "kind": "notice", "notice": notice }))
    }

    /// Reads the latest file grants and preferences, keeping an implicitly resolved source.
    fn read_native_settings(&self) -> io::Result<Value> {
        let mut settings = profile_settings::load(self.settings.read_checked()?);
        if self.cache_available {
            profile_settings::resolve_default_source(&mut settings, &self.cache_path);
        }
        Ok(settings)
    }

    /// Applies a patch to the latest native settings under the filesystem permissions lock.
    fn update_settings(&mut self, patch: &Value) -> io::Result<Option<Value>> {
        let _lock = if self.worker.configured() {
            None
        } else {
            let lock = self.settings.open_lock()?;
            lock.try_lock().map_err(io::Error::from)?;
            self.current_settings = self.read_native_settings()?;
            Some(lock)
        };
        if let Some(policies) = patch.get("logPolicies") {
            native_logs::Policies::parse(policies)?;
        }
        let next = profile_settings::patch(&self.current_settings, patch).map_err(invalid)?;
        self.save_settings(next)
    }

    /// Persists one complete settings snapshot and returns it to its caller.
    fn save_settings(&mut self, settings: Value) -> io::Result<Option<Value>> {
        self.settings.write(&settings)?;
        self.current_settings = settings;
        Ok(Some(self.current_settings.clone()))
    }

    /// Forwards requests to the compatibility runtime, starting it on the first dependent request.
    fn forward(&mut self, frame: Value, desktop: impl Write) -> io::Result<()> {
        let id = request_id(&frame)?;
        let result = self.worker.forward(
            frame,
            || {
                let mut open = self.open_frame.clone();
                open["params"]["rawSettings"] = self.current_settings.clone();
                open
            },
            |output| {
                spawn_reader(Endpoint::Worker, self.incoming.clone(), move || {
                    BufReader::new(output)
                })
            },
        );
        if let Err(error) = result {
            return send(desktop, &response(id, Err(&error.to_string())));
        }
        Ok(())
    }

    /// Records compatibility startup results and replays requests under their original IDs.
    fn finish_worker_open(
        &mut self,
        mut result: Value,
        success: bool,
        mut desktop: impl Write,
        cache: &CacheQueue,
    ) -> io::Result<()> {
        let waiting = self.worker.finish_open();
        if !success || !result["settings"].is_object() {
            for frame in waiting {
                send(
                    &mut desktop,
                    &response(
                        request_id(&frame)?,
                        Err("The compatibility backend could not open the profile."),
                    ),
                )?;
            }
            return Err(invalid(
                "The compatibility backend could not open the profile.",
            ));
        }
        self.worker_cache_available = result["cacheAvailable"] == true;
        if self.worker_cache_available {
            self.cache_available = cache_profile::is_current(&self.cache_path).unwrap_or(false);
        }
        self.current_settings = result["settings"].take();
        for frame in waiting {
            self.route_desktop(frame, &mut desktop, cache)?;
        }
        Ok(())
    }

    /// Reports native failures through an active worker or directly to the renderer.
    fn send_cache_result(&mut self, mut desktop: impl Write, mut frame: Value) -> io::Result<()> {
        if let Some(event) = frame.get("nativeUsage") {
            if event.is_object() {
                self.publish_native_event(desktop, event.clone())?;
            }
            return Ok(());
        }
        if let Some(events) = frame
            .as_object_mut()
            .and_then(|frame| frame.remove("logEvents"))
            && let Value::Array(events) = events
        {
            for event in events {
                send_event(&mut desktop, event)?;
            }
            if frame["kind"] == "response" {
                return send(desktop, &frame);
            }
            return Ok(());
        }
        if let Some(result) = frame.get("nativeThread") {
            if let Some(error) = result["error"].as_str() {
                send_event(
                    desktop,
                    json!({"type":"error", "requestType":"threads.subAgents.list", "message":error}),
                )?;
            } else if result["event"].is_object() {
                self.publish_native_event(desktop, result["event"].clone())?;
            }
            return Ok(());
        }
        if let Some(result) = frame
            .as_object_mut()
            .and_then(|fields| fields.remove("nativeTurn"))
        {
            if let Some(error) = result["error"].as_str() {
                send_event(
                    &mut desktop,
                    json!({"type": "error", "requestType": "turn.start", "message": error}),
                )?;
            }
            if result["event"]["type"] == "turn.completed" {
                self.publish_native_event(desktop, result["event"].clone())?;
            }
            return Ok(());
        }
        if let Some(result) = frame
            .as_object_mut()
            .and_then(|values| values.remove("sourceCatalog"))
        {
            return self
                .worker
                .send(&response(request_id(&frame)?, Ok(Some(result))));
        }
        if let Some(result) = frame
            .as_object_mut()
            .and_then(|values| values.remove("catalogBootstrap"))
        {
            let id = request_id(&frame)?;
            if result.is_object() {
                send_event(
                    &mut desktop,
                    json!({ "type": "projects.updated", "projects": result["projects"] }),
                )?;
                send_event(
                    &mut desktop,
                    json!({ "type": "projectGroups.updated", "snapshot": result["groups"] }),
                )?;
            }
            return self
                .worker
                .send(&response(id, Ok(Some(json!(result.is_object())))));
        }
        if frame["kind"] == "response" {
            if let Some(event) = frame
                .as_object_mut()
                .and_then(|values| values.remove("cacheEvent"))
            {
                send_event(&mut desktop, event)?;
            }
            return send(desktop, &frame);
        }
        if self.worker.ready() {
            return self.worker.send(&frame);
        }
        let params = &frame["params"];
        let message = params["message"]
            .as_str()
            .unwrap_or("Application cache request failed.");
        send_event(
            &mut desktop,
            json!({
                "type": "error", "requestType": params["request"]["type"], "message": message,
            }),
        )?;
        send(desktop, &response(request_id(&frame)?, Err(message)))
    }
}

/// Keeps cache errors in the existing application log and error event stream.
fn cache_result(id: u64, request: Value, result: Result<Value, CacheError>) -> Value {
    if matches!(
        request["type"].as_str(),
        Some("native.usage.rate" | "native.usage.token")
    ) {
        let event = result.unwrap_or_else(|error| {
            eprintln!("Usage history update failed: {error}");
            Value::Null
        });
        return json!({"nativeUsage":event});
    }
    if let Some(method) = request["type"].as_str()
        && (native_logs::Operation::for_request(method).is_some()
            || method.starts_with("native.logs."))
    {
        let internal = method.starts_with("native.logs.");
        return match result {
            Ok(mut value) => {
                let mut frame = if internal {
                    json!({})
                } else {
                    response(id, Ok(Some(value["reply"].take())))
                };
                frame["logEvents"] = value["events"].take();
                frame
            }
            Err(error) if internal => {
                eprintln!("Application log operation failed: {error}");
                json!({"logEvents":[]})
            }
            Err(error) => response(id, Err(&error.to_string())),
        };
    }
    if request["type"] == "native.thread.discover" {
        return match result {
            Ok(event) => json!({"nativeThread":{"event":event}}),
            Err(error) => json!({"nativeThread":{"error":error.to_string()}}),
        };
    }
    if request["type"] == "native.turn.observe" {
        return json!({"nativeTurn": {"event": request["event"], "error": result.err().map(|error| error.to_string())}});
    }
    if request["type"] == "catalog.sources" {
        let value = result.unwrap_or_else(|error| {
            eprintln!("source catalogue read failed: {error}");
            Value::Null
        });
        return json!({ "id": id, "sourceCatalog": value });
    }
    if request["type"] == "catalog.publish" {
        let value = result.unwrap_or_else(|error| {
            eprintln!("project catalogue startup failed: {error}");
            Value::Null
        });
        return json!({ "id": id, "catalogBootstrap": value });
    }
    match result {
        Ok(mut value) => {
            if request["type"]
                .as_str()
                .and_then(crate::project_entries::Operation::for_request)
                .is_some()
            {
                let mut frame = response(id, Ok(Some(value["reply"].take())));
                if value["projects"].is_array() {
                    frame["cacheEvent"] =
                        json!({"type":"projects.updated","projects":value["projects"]});
                }
                return frame;
            }
            let mut frame = response(id, Ok(Some(value)));
            if request["type"]
                .as_str()
                .is_some_and(|method| method.starts_with("projectGroups."))
            {
                frame["cacheEvent"] =
                    json!({ "type": "projectGroups.updated", "snapshot": frame["result"] });
            } else if request["type"] == "projects.list" {
                frame["cacheEvent"] =
                    json!({ "type": "projects.updated", "projects": frame["result"] });
            }
            frame
        }
        Err(error) => json!({
            "kind": "request", "id": id, "method": "error.report",
            "params": { "request": request, "message": error.to_string() },
        }),
    }
}
