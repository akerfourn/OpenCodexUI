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
use crate::native_runtime::{self, NativeRuntime};
use crate::native_sessions::{NativeCall, NativeSessions};
use crate::profile_settings;

const PROTOCOL_VERSION: u64 = 1;
const WORKSPACE_POLL_INTERVAL: Duration = Duration::from_secs(5);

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
    let (cache, cache_thread) =
        CacheQueue::start(session.cache_path.clone(), move |id, request, result| {
            incoming
                .send(Incoming {
                    endpoint: Endpoint::Cache,
                    message: Ok(Some(cache_result(id, request, result))),
                })
                .is_ok()
        })?;
    send(
        &mut desktop,
        &response(id, Ok(Some(session.current_settings.clone()))),
    )?;
    let routed = session.route(&messages, &mut desktop, &cache);
    drop(cache);
    drop(messages);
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
    native_sessions: NativeSessions,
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
        let directory = frame["params"]["userDataPath"]
            .as_str()
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| invalid("Expected an absolute application data path."))?;
        let settings = JsonFile::new(directory, "settings.json");
        let cache_available = cache_profile::prepare(directory).unwrap_or_else(|error| {
            eprintln!("SQLite cache unavailable: {error}");
            false
        });
        let mut current_settings = profile_settings::load(settings.read());
        let cache_path = cache_profile::path(directory);
        if !worker.configured()
            && cache_available
            && matches!(
                current_settings["defaultSourceId"].as_str(),
                None | Some("default")
            )
            && let Ok(source) = Source::select(&cache_path, None, &current_settings)
        {
            current_settings["defaultSourceId"] = json!(source.id);
        }
        let emoji_catalog = EmojiCatalog::new(directory);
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
            native_sessions: NativeSessions::default(),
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
        loop {
            let incoming = if maintain_workspaces {
                let now = Instant::now();
                if now >= next_maintenance {
                    let context = self.native_context();
                    self.native_runtime.maintain_workspaces(context)?;
                    next_maintenance = now + WORKSPACE_POLL_INTERVAL;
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
                (Endpoint::ManagedCodex { handle, stderr }, frame) => {
                    self.route_managed_codex(&handle, stderr, frame)?
                }
                (Endpoint::ManagedCodexWrite(id), result) => {
                    self.send_managed_reply(id, result.map(|_| ()))?
                }
                (Endpoint::NativeCall(call), _) => self.native_call(*call, &mut desktop)?,
                (Endpoint::NativeOutput, Ok(Some(frame))) => send(&mut desktop, &frame)?,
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
                    if application_catalog::Source::select(
                        &self.cache_path,
                        source_id,
                        &self.current_settings,
                    )
                    .is_ok_and(|source| source.is_remote())
                    {
                        return send(
                            desktop,
                            &response(
                                id,
                                Err("Enter a path on the WSL or SSH source to open its project."),
                            ),
                        );
                    }
                    match self.dialogs.open_project(id, &frame["params"]) {
                        Ok(dialog) => send(desktop, &dialog),
                        Err(error) => send(desktop, &response(id, Err(error))),
                    }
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
                    let result =
                        profile_settings::patch(&self.current_settings, &frame["params"]["patch"])
                            .map_err(invalid)
                            .and_then(|next| self.save_settings(next));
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
                        json!({ "hasActiveTurns": self.codex.has_active_turns(), "hasActiveDebugger": false }),
                    )),
                ),
            ),
            Some("renderer.reset" | "dictation.cancel") if !self.worker.started() => {
                send(desktop, &response(id, Ok(None)))
            }
            Some("error.report") if !self.worker.started() => {
                let request = &frame["params"]["request"];
                let message = frame["params"]["message"]
                    .as_str()
                    .unwrap_or("Application request failed.");
                send_event(
                    &mut desktop,
                    json!({
                        "type": "error", "requestType": request["type"], "message": message,
                    }),
                )?;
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

    /// Runs requests against the native profile without introducing an implicit compatibility worker.
    fn submit_native(&mut self, id: u64, request: Value, desktop: impl Write) -> io::Result<()> {
        let context = self.native_context();
        match self
            .require_cache()
            .and_then(|()| self.native_runtime.submit(id, request, context))
        {
            Ok(()) => Ok(()),
            Err(error) => send(desktop, &response(id, Err(&error.to_string()))),
        }
    }

    /// Captures the current profile for native request and maintenance tasks.
    fn native_context(&self) -> native_runtime::Context {
        native_runtime::Context {
            cache: self.cache_path.clone(),
            settings: self.current_settings.clone(),
            options: self.open_frame["params"].clone(),
            incoming: self.incoming.clone(),
            histories: self.native_runtime.histories(),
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
            send_event(&mut desktop, event)?;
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
            return self
                .codex
                .open(
                    &source,
                    &self.current_settings,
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
                    for event in
                        self.native_sessions
                            .receive(&key.source_id, &frame, &mut self.codex)
                    {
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
                        send_event(&mut desktop, event)?;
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
                    let message = ended
                        .err()
                        .map(|error| error.to_string())
                        .unwrap_or_else(|| "Codex app-server disconnected.".to_owned());
                    for event in self.native_sessions.disconnected(&key.source_id, &message) {
                        send_event(&mut desktop, event)?;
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
                send_event(desktop, result["event"].clone())?;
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
        Ok(value) => {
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
