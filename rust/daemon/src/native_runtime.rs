use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::application_catalog::{self, Source};
use crate::application_wire::{Endpoint, Incoming, invalid, response};
use crate::native_codex_dictation::Dictation;
use crate::native_command_runs::CommandRun;
use crate::native_debug::Debugger;
use crate::native_file_preview::{FilePreviews, PreviewRequests};
use crate::native_local_dictation::LocalDictation;
use crate::native_plugins::{self, Catalogs};
use crate::native_profile::string;
use crate::native_project_rules::RuleRuntime;
use crate::native_project_search::{self, FileIndexes};
use crate::native_project_trust::ProjectTrust;
use crate::native_sessions::{CALL_TIMEOUT, NativeCall, NativeCommand};
use crate::native_source_update::{self, Installations, ReleaseCheck};
use crate::native_workspace_files::Helpers as SourceFileHelpers;
use crate::source_paths::SourcePaths;
use crate::{
    cache_profile, child_process, native_chat, native_desktop_reads, native_tools, native_usage,
    native_workspace, project_groups,
};

const MAX_TASKS: usize = 32;
const PRIVATE_TURN_TIMEOUT: Duration = Duration::from_secs(120);

/// Runs application-level work on Rust threads while the connection loop routes source frames.
#[derive(Default)]
pub(crate) struct NativeRuntime {
    tasks: Vec<JoinHandle<()>>,
    maintenance: Option<JoinHandle<()>>,
    usage_refreshes: HashMap<String, JoinHandle<()>>,
    dictation: Dictation,
    local_dictation: LocalDictation,
    debugger: Arc<Debugger>,
    histories: Arc<crate::native_chat_history::Histories>,
    file_indexes: Arc<FileIndexes>,
    plugin_catalogs: Arc<Catalogs>,
    source_file_helpers: Arc<SourceFileHelpers>,
    source_installations: Arc<Installations>,
    previews: Arc<FilePreviews>,
    project_rules: Arc<RuleRuntime>,
    project_trust: Arc<ProjectTrust>,
    stopping: Arc<AtomicBool>,
}

/// The immutable profile settings and explicit application connection captured for one request.
#[derive(Clone)]
pub(crate) struct Context {
    pub cache: PathBuf,
    pub settings: Value,
    pub options: Value,
    pub incoming: mpsc::SyncSender<Incoming>,
    pub debugger: Arc<Debugger>,
    pub histories: Arc<crate::native_chat_history::Histories>,
    pub file_indexes: Arc<FileIndexes>,
    pub plugin_catalogs: Arc<Catalogs>,
    pub source_file_helpers: Arc<SourceFileHelpers>,
    pub source_installations: Arc<Installations>,
    pub previews: PreviewRequests,
    pub project_rules: Arc<RuleRuntime>,
    pub project_trust: Arc<ProjectTrust>,
    pub remote_access: Option<Arc<crate::native_remote_access::RemoteAccess>>,
    pub stopping: Arc<AtomicBool>,
}

/// A task's capability for one initialized source generation.
pub(crate) struct Connected<'a> {
    context: &'a Context,
    configured_source: Arc<Source>,
    pub source_id: String,
    pub paths: SourcePaths,
    generation: u64,
    codex_home: Option<String>,
}

impl NativeRuntime {
    /// Shares the application-owned debugger and its catalogue with request tasks.
    pub fn debugger(&self) -> Arc<Debugger> {
        self.debugger.clone()
    }

    /// Shares pagination state only within this application connection.
    pub fn histories(&self) -> Arc<crate::native_chat_history::Histories> {
        self.histories.clone()
    }

    /// Shares each short-lived filesystem index across autocomplete requests.
    pub fn file_indexes(&self) -> Arc<FileIndexes> {
        self.file_indexes.clone()
    }

    /// Shares bounded plugin pages and orders catalog changes per source.
    pub fn plugin_catalogs(&self) -> Arc<Catalogs> {
        self.plugin_catalogs.clone()
    }

    /// Shares rule restart state across tasks submitted to this runtime.
    pub fn project_rules(&self) -> Arc<RuleRuntime> {
        self.project_rules.clone()
    }

    /// Shares source-scoped trust warnings across requests and the relay.
    pub fn project_trust(&self) -> Arc<ProjectTrust> {
        self.project_trust.clone()
    }

    /// Lets tasks waiting on another application release their wait when this connection closes.
    pub fn shutdown_signal(&self) -> Arc<AtomicBool> {
        self.stopping.clone()
    }

    /// Shares source helper preparation only within this application connection.
    pub fn source_file_helpers(&self) -> Arc<SourceFileHelpers> {
        self.source_file_helpers.clone()
    }

    /// Keeps verified installation metadata available between source catalogue requests.
    pub fn source_installations(&self) -> Arc<Installations> {
        self.source_installations.clone()
    }

    /// Pins viewer operations to the renderer submitting this application request.
    pub fn file_previews(&self) -> PreviewRequests {
        self.previews.requests()
    }

    /// Revokes live or pending URLs on renderer loss.
    pub fn clear_file_previews(&self) {
        self.previews.clear();
    }

    /// Runs a native request and journals failures without retaining its input payload.
    pub fn submit(&mut self, id: u64, request: Value, context: Context) -> io::Result<()> {
        self.spawn(id, context, move |context| {
            execute(context, &request).inspect_err(|error| {
                let _ = context.emit(json!({
                    "type": "native.logs.error",
                    "message": error.to_string(),
                    "requestType": request["type"].as_str(),
                    "sourceId": request["sourceId"].as_str(),
                    "threadId": request["threadId"].as_str(),
                    "turnId": request["turnId"].as_str(),
                }));
            })
        })
    }

    /// Schedules a recording without dispatching its audio through general application routes.
    pub fn submit_dictation(
        &mut self,
        id: u64,
        mut input: Value,
        public_reply: bool,
        context: Context,
    ) -> io::Result<()> {
        let recording = self.dictation.reserve(&input, &context.settings)?;
        let local = (input["backend"] == "local")
            .then(|| self.local_dictation.begin(None))
            .transpose()?;
        self.spawn(id, context, move |context| {
            let text = if let Some(local) = local {
                let audio = std::mem::take(&mut input["audioBase64"]);
                let audio = match audio {
                    Value::String(audio) => audio,
                    _ => return Err(invalid("Invalid dictation recording.")),
                };
                let language = required(&input, "language")?.to_owned();
                local.transcribe(context, audio, language, || {
                    recording.is_cancelled() || context.is_stopping()
                })?
            } else {
                recording.transcribe(context, input)?
            };
            Ok(if public_reply {
                json!({"text":text})
            } else {
                json!(text)
            })
        })
    }

    /// Clears the isolated recording on renderer or application shutdown.
    pub fn cancel_dictation(&self) {
        self.dictation.cancel(None, None);
        self.local_dictation.cancel_install(None);
    }

    /// Acknowledges an explicit cancellation asynchronously after the isolated process exits.
    pub fn request_dictation_cancel(
        &self,
        session_id: &str,
        id: u64,
        output: mpsc::SyncSender<Incoming>,
    ) -> bool {
        self.dictation.cancel(Some(session_id), Some((id, output)))
    }

    /// Runs model changes independently of the Codex session and conversation database.
    pub fn submit_dictation_model(
        &mut self,
        id: u64,
        request: &Value,
        context: Context,
    ) -> io::Result<()> {
        match request["type"].as_str() {
            Some("dictation.models.install") => {
                let job = self
                    .local_dictation
                    .begin(Some(required(request, "modelId")?))?;
                self.spawn(id, context, move |context| job.install(context))
            }
            Some("dictation.models.remove") => {
                let job = self.local_dictation.begin(None)?;
                self.spawn(id, context, move |context| job.remove(context))
            }
            Some("dictation.models.state") => {
                let local = self.local_dictation.clone();
                self.spawn(id, context, move |context| local.state(context))
            }
            _ => Err(invalid("Unsupported dictation model request.")),
        }
    }

    /// Acknowledges installation cancellation after the worker files have closed.
    pub fn request_model_cancel(&self, id: u64, output: mpsc::SyncSender<Incoming>) -> bool {
        self.local_dictation.cancel_install(Some((id, output)))
    }

    /// Runs one supervised native operation on the application task pool.
    fn spawn(
        &mut self,
        id: u64,
        context: Context,
        operation: impl FnOnce(&Context) -> io::Result<Value> + Send + 'static,
    ) -> io::Result<()> {
        self.spawn_task(move || {
            let result = operation(&context);
            let reply = match result {
                Ok(value) => response(id, Ok(Some(value))),
                Err(error) => response(id, Err(&error.to_string())),
            };
            let _ = context.output(reply);
        })
    }

    /// Reads only the shared remote projection and replies on the relay connection.
    pub fn submit_remote_read(
        &mut self,
        context: Context,
        call: crate::native_remote_access::chat::ReadCall,
    ) {
        use opencodex_remote_protocol::ChatOutcome;

        let reply = call.reply.clone();
        if self.spawn_task(move || {
            if !call.reply.is_closed() {
                let result = call.read(&context);
                let _ = call.reply.try_send(result);
            }
        }).is_err() {
            let _ = reply.try_send(ChatOutcome::Busy);
        }
    }

    /// Bounds local and remote operations on the same supervised task pool.
    fn spawn_task(&mut self, operation: impl FnOnce() + Send + 'static) -> io::Result<()> {
        self.tasks.retain(|task| !task.is_finished());
        if self.tasks.len() == MAX_TASKS {
            return Err(io::Error::other("The daemon application queue is full."));
        }
        self.tasks.push(
            thread::Builder::new()
                .name("native-application".into())
                .spawn(operation)?,
        );
        Ok(())
    }

    /// Processes durable queued removals on one task without blocking the application relay.
    pub fn maintain_workspaces(&mut self, context: Context) -> io::Result<()> {
        if self
            .maintenance
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return Ok(());
        }
        if let Some(task) = self.maintenance.take() {
            join_task(task)?;
        }
        self.maintenance = Some(
            thread::Builder::new()
                .name("workspace-maintenance".into())
                .spawn(move || {
                    if let Err(error) = crate::native_worktree_lifecycle::poll(&context) {
                        let _ = context.emit(json!({"type":"error","message":error.to_string()}));
                    }
                })?,
        );
        Ok(())
    }

    /// Refreshes the source's quotas after a completed desktop turn without blocking the relay.
    pub fn refresh_usage(&mut self, context: Context, source: &str) -> io::Result<()> {
        self.usage_refreshes.retain(|_, task| !task.is_finished());
        if self.usage_refreshes.len() >= MAX_TASKS || self.usage_refreshes.contains_key(source) {
            return Ok(());
        }
        let key = source.to_owned();
        let task = thread::Builder::new()
            .name("usage-refresh".into())
            .spawn(move || {
                if let Err(error) = native_usage::read(&context, Some(&key), "turnCompleted") {
                    eprintln!("Usage refresh failed: {error}");
                }
            })?;
        self.usage_refreshes.insert(source.into(), task);
        Ok(())
    }

    /// Lets outstanding calls settle after the engine and application mailbox close.
    pub fn join(self) -> io::Result<()> {
        self.stopping.store(true, Ordering::Release);
        self.previews.shutdown();
        let mut result = self.debugger.join();
        for task in self
            .tasks
            .into_iter()
            .chain(self.maintenance)
            .chain(self.usage_refreshes.into_values())
        {
            result = result.and(join_task(task));
        }
        result
    }
}

/// Reports an unexpected panic without detaching application work at shutdown.
fn join_task(task: JoinHandle<()>) -> io::Result<()> {
    task.join()
        .map_err(|_| io::Error::other("Native application task failed."))
}

impl Context {
    /// Reports shutdown to bounded waits that do not depend on the daemon mailbox.
    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    /// Looks up a persisted source and waits for the selected generation to accept calls.
    pub fn connect(
        &self,
        source_id: Option<&str>,
        explicit: bool,
        restart: bool,
        force: bool,
    ) -> io::Result<Connected<'_>> {
        let source = Arc::new(Source::select(&self.cache, source_id, &self.settings)?);
        let source_id = source.id.clone();
        let paths = source.paths()?;
        let _update =
            crate::native_worktree_activity::source_update_guard(&self.cache, &source_id, false)?;
        let result = self.call(NativeCommand::Connect {
            source: source.clone(),
            explicit,
            restart,
            force,
        })?;
        let generation = result["generation"]
            .as_u64()
            .ok_or_else(|| invalid("Codex did not open a native session."))?;
        if result["opened"] == true {
            self.project_rules.set_ready(&source.id);
            crate::native_source_detection::record_connection(
                self,
                &source,
                &result["codexUserAgent"],
            )?;
        }
        Ok(Connected {
            context: self,
            configured_source: source,
            source_id,
            paths,
            generation,
            codex_home: result["codexHome"].as_str().map(str::to_owned),
        })
    }

    /// Borrows an already running idle source without ever starting an engine.
    pub fn ready(&self, source_id: &str) -> io::Result<Option<Connected<'_>>> {
        let _update =
            crate::native_worktree_activity::source_update_guard(&self.cache, source_id, false)?;
        let source = Arc::new(Source::select(
            &self.cache,
            Some(source_id),
            &self.settings,
        )?);
        let paths = source.paths()?;
        let result = self.call(NativeCommand::Ready {
            source_id: source_id.into(),
        })?;
        Ok(result["generation"].as_u64().map(|generation| Connected {
            context: self,
            configured_source: source,
            source_id: source_id.into(),
            paths,
            generation,
            codex_home: result["codexHome"].as_str().map(str::to_owned),
        }))
    }

    /// Stops a source before modifying its persisted connection identity.
    pub fn stop_source(&self, source_id: &str, force: bool) -> io::Result<Value> {
        self.call(NativeCommand::Stop {
            source_id: source_id.into(),
            force,
        })
    }

    /// Reserves an idle source in the session owner and remembers whether to resume it afterwards.
    pub fn begin_source_update(&self, source_id: &str) -> io::Result<bool> {
        let result = self.call(NativeCommand::BeginUpdate {
            source_id: source_id.into(),
        })?;
        result
            .as_bool()
            .ok_or_else(|| invalid("Invalid source update reservation."))
    }

    /// Allows new source sessions again once the updater has exited.
    pub fn end_source_update(&self, source_id: &str) -> io::Result<()> {
        self.call(NativeCommand::EndUpdate {
            source_id: source_id.into(),
        })
        .map(drop)
    }

    /// Uses the usual application event envelope for desktop and headless consumers alike.
    pub fn emit(&self, event: Value) -> io::Result<()> {
        self.output(json!({"kind": "notice", "notice": {"type": "event", "event": event}}))
    }

    /// Waits on a local correlation while renderer input and Codex output continue to flow.
    fn call(&self, command: NativeCommand) -> io::Result<Value> {
        await_reply(self.enqueue(command)?)
    }

    /// Registers work before waiting for its reply on a request task.
    fn enqueue(&self, command: NativeCommand) -> io::Result<mpsc::Receiver<io::Result<Value>>> {
        let (reply, result) = mpsc::channel();
        self.incoming
            .send(Incoming {
                endpoint: Endpoint::NativeCall(Box::new(NativeCall { command, reply })),
                message: Ok(None),
            })
            .map_err(|_| application_closed())?;
        Ok(result)
    }

    /// Returns JSON frames through the single application writer.
    fn output(&self, frame: Value) -> io::Result<()> {
        self.incoming
            .send(Incoming {
                endpoint: Endpoint::NativeOutput,
                message: Ok(Some(frame)),
            })
            .map_err(|_| application_closed())
    }
}

impl Connected<'_> {
    /// Shares the checked file helper installation for this source generation.
    pub fn file_helpers(&self) -> &SourceFileHelpers {
        &self.context.source_file_helpers
    }

    /// Locks config updates for this checkout across instances sharing the application profile.
    pub fn project_config_guard(&self, root: &str) -> io::Result<std::fs::File> {
        let mut root = self.paths.normalize(root)?;
        if self.paths.is_windows(&root) {
            root = root.to_lowercase();
        }
        crate::native_worktree_activity::project_config_guard(self.context, &self.source_id, &root)
    }

    /// Prevents workspace maintenance from changing paths used by an active debugger.
    pub fn require_debugger_idle(&self, paths: &[&str]) -> io::Result<()> {
        self.context.debugger.require_idle(&self.source_id, paths)
    }

    /// Identifies the running source instance owning the process and filesystem handles.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Prevents data from this engine generation from being applied to a replaced endpoint.
    pub fn verify_current(&self, db: &rusqlite::Connection) -> io::Result<()> {
        self.configured_source.verify_current(db)
    }

    /// Returns the attachment root reported by this source generation.
    pub fn codex_home(&self) -> io::Result<&str> {
        self.codex_home
            .as_deref()
            .ok_or_else(|| invalid("Codex did not report an attachment storage root."))
    }

    /// Invokes one normalized relay method, pinned to the generation that opened it.
    pub fn call(&self, method: &'static str, params: Value) -> io::Result<Value> {
        await_reply(self.enqueue_rpc(method, params)?)
    }

    /// Starts a small group of same-source metadata reads before waiting for their replies.
    pub fn call_batch(
        &self,
        method: &'static str,
        params: impl IntoIterator<Item = Value>,
    ) -> Vec<io::Result<Value>> {
        params
            .into_iter()
            .map(|params| self.enqueue_rpc(method, params))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|result| result.and_then(await_reply))
            .collect()
    }

    /// Registers each source RPC against the connection generation that owns its paths.
    fn enqueue_rpc(
        &self,
        method: &'static str,
        params: Value,
    ) -> io::Result<mpsc::Receiver<io::Result<Value>>> {
        self.context.enqueue(NativeCommand::Rpc {
            source_id: self.source_id.clone(),
            generation: self.generation,
            method,
            params,
        })
    }

    /// Runs a bounded source process with buffered output and a generation-owned handle.
    pub fn process(&self, path: &str, argv: &[&str], timeout_ms: u64) -> io::Result<Value> {
        self.process_with_output_cap(path, argv, timeout_ms, 2_000_000)
    }

    /// Runs a source process using the output budget of the requesting tool.
    pub fn process_with_output_cap(
        &self,
        path: &str,
        argv: &[&str],
        timeout_ms: u64,
        output_bytes_cap: usize,
    ) -> io::Result<Value> {
        self.capture_process(path, argv, timeout_ms, output_bytes_cap, None, None)
    }

    /// Sends bounded binary input to a supervised process in the source filesystem.
    pub fn process_with_input(
        &self,
        path: &str,
        argv: &[&str],
        timeout_ms: u64,
        output_bytes_cap: usize,
        input: &[u8],
    ) -> io::Result<Value> {
        self.capture_process(path, argv, timeout_ms, output_bytes_cap, Some(input), None)
    }

    /// Releases the watcher on failure and closes stdin after the complete input frame.
    pub fn capture_process(
        &self,
        path: &str,
        argv: &[&str],
        timeout_ms: u64,
        output_bytes_cap: usize,
        input: Option<&[u8]>,
        environment: Option<&Value>,
    ) -> io::Result<Value> {
        let handle = format!("opencodex-daemon-{}", uuid::Uuid::new_v4());
        let exit_timeout =
            CALL_TIMEOUT.max(Duration::from_millis(timeout_ms) + Duration::from_secs(5));
        let exit = self.context.enqueue(NativeCommand::WatchProcess {
            source_id: self.source_id.clone(),
            generation: self.generation,
            handle: handle.clone(),
            deadline: Instant::now() + CALL_TIMEOUT + exit_timeout,
        })?;
        let mut params = json!({
            "argv": argv, "workingDirectory":path, "processHandle": handle,
            "timeoutMs": timeout_ms, "outputBytesCap": output_bytes_cap, "streamStdoutStderr":false
        });
        if input.is_some() {
            params["streamStdin"] = json!(true);
        }
        if let Some(environment) = environment {
            params["env"] = environment.clone();
        }
        let result = self.call("opencodex/process/spawn", params).and_then(|_| {
            if let Some(input) = input
                && let Err(error) = self.write_process_input(&handle, input)
            {
                if let Ok(ended) = exit.try_recv() {
                    return ended;
                }
                let _ = self.call("opencodex/process/kill", json!({"processHandle":handle}));
                return Err(error);
            }
            await_reply_with_timeout(exit, exit_timeout)
        });
        if result.is_err() {
            let _ = self.context.call(NativeCommand::ForgetProcess {
                source_id: self.source_id.clone(),
                handle,
            });
        }
        result
    }

    /// Sends bounded input chunks and closes stdin only after the last complete chunk.
    fn write_process_input(&self, handle: &str, input: &[u8]) -> io::Result<()> {
        let mut chunks = input.chunks(48 * 1024).peekable();
        if chunks.peek().is_none() {
            self.call(
                "opencodex/process/writeStdin",
                json!({"processHandle":handle,"closeStdin":true}),
            )?;
        }
        while let Some(chunk) = chunks.next() {
            self.call(
                "opencodex/process/writeStdin",
                json!({"processHandle":handle,"deltaBase64":STANDARD.encode(chunk),"closeStdin":chunks.peek().is_none()}),
            )?;
        }
        Ok(())
    }

    /// Registers and sends the spawn in one relay action so that stop cannot race ahead of it.
    pub fn start_command(
        &self,
        run: Arc<CommandRun>,
        argv: Vec<String>,
        environment: Option<Value>,
    ) -> io::Result<Value> {
        self.context.call(NativeCommand::StartRun {
            generation: self.generation,
            run: run.clone(),
            params: run.spawn_params(argv, environment),
        })?;
        Ok(run.snapshot())
    }

    /// Runs one private turn and releases its subscription even if the answer fails or times out.
    pub fn private_turn(&self, thread_id: &str, params: Value) -> io::Result<Value> {
        let (completion, finished) = mpsc::channel();
        self.context.call(NativeCommand::WatchPrivateTurn {
            source_id: self.source_id.clone(),
            generation: self.generation,
            thread_id: thread_id.into(),
            spark: params["model"] == "gpt-5.3-codex-spark",
            completion,
        })?;
        let deadline = Instant::now() + PRIVATE_TURN_TIMEOUT;
        let mut started = None;
        let result = (|| {
            let reply = self.call("opencodex/turn/start", params)?;
            let turn_id = required(&reply["turn"], "id")?;
            started = Some(turn_id.to_owned());
            let completed = await_reply_with_timeout(
                finished,
                deadline.saturating_duration_since(Instant::now()),
            )?;
            if completed["id"] != turn_id {
                return Err(invalid("Codex completed a different private turn."));
            }
            Ok(completed)
        })();
        if result.is_err()
            && let Some(turn_id) = started
        {
            let _ = self.call(
                "opencodex/turn/interrupt",
                json!({"threadId":thread_id,"turnId":turn_id}),
            );
        }
        let _ = self.call(
            "opencodex/thread/unsubscribe",
            json!({"threadId":thread_id}),
        );
        let _ = self.context.call(NativeCommand::ReleasePrivateTurn {
            source_id: self.source_id.clone(),
            generation: self.generation,
            thread_id: thread_id.into(),
        });
        result
    }
}

/// Preserves the distinction between an observed rejection and a transport timeout.
fn await_reply(result: mpsc::Receiver<io::Result<Value>>) -> io::Result<Value> {
    await_reply_with_timeout(result, CALL_TIMEOUT)
}

/// Keeps long-running source process watches apart from ordinary RPC timeouts.
fn await_reply_with_timeout(
    result: mpsc::Receiver<io::Result<Value>>,
    timeout: Duration,
) -> io::Result<Value> {
    result.recv_timeout(timeout).map_err(|error| match error {
        mpsc::RecvTimeoutError::Disconnected => application_closed(),
        mpsc::RecvTimeoutError::Timeout => {
            io::Error::new(io::ErrorKind::TimedOut, "Timed out waiting for Codex.")
        }
    })?
}

/// Checks whether a desktop request has a native implementation without starting a worker.
pub(crate) fn supports(method: &str) -> bool {
    let standard = matches!(
        method,
        "projects.open"
            | "debug"
            | "projects.clone"
            | "projects.context.sync"
            | "projectWorkspaces.create"
            | "projectWorkspaces.discover"
            | "projectWorkspaces.move"
            | "projectWorkspaces.moves.reconcile"
            | "projectWorkspaces.remove"
            | "projectWorkspaces.removals.inspect"
            | "projectWorkspaces.removals.reconcile"
            | "projectWorkspaces.removals.cancel"
            | "projectWorkspaces.removals.retry"
            | "projectWorkspaces.creations.reconcile"
            | "projectWorkspaces.lock.read"
            | "projectWorkspaces.lock.update"
            | "projectWorkspaces.relocate"
            | "projectWorkspaces.rename"
            | "projectWorkspaces.workStatus.update"
            | "projectWorkspaces.activity"
            | "projectWorkspaces.diskUsage.read"
            | "projectWorkspaces.changes.read"
            | "projectWorkspaces.execution.reconcile"
            | "projectWorkspaces.prepare"
            | "projectCommands.run"
            | "projectCommands.stop"
            | "projectRules.list"
            | "projectRules.apply"
            | "projectRules.test"
            | "projectRules.restart"
            | "project.trust"
            | "project.trust.dismiss"
            | "models.list"
            | "git.version"
            | "git.status"
            | "git.tags"
            | "files.search"
            | "skills.search"
            | "docker.compose.snapshot.read"
            | "docker.compose.service.up"
            | "docker.compose.service.stop"
            | "docker.compose.service.restart"
            | "docker.compose.service.logs.read"
            | "usage.read"
            | "usage.history.read"
            | "usage.reset.consume"
            | "threads.workspace.history"
            | "threads.workspace.select"
            | "threads.workspace.reconcile"
            | "threads.collaboration.list"
            | "sourceInstances.list"
            | "sourceInstances.start"
            | "sourceInstances.stop"
            | "sourcePermissions.read"
            | "sourcePermissions.change"
            | "sourceInstances.restart"
            | "sources.create"
            | "sources.update"
            | "sources.delete"
            | "sources.sync"
            | "sources.resources.read"
            | "sources.codexRelease.check"
            | "sources.codexUpdate.apply"
            | "projectWorkspaces.list"
            | "projectWorkspaces.creations.list"
            | "projectWorkspaces.removals.list"
            | "projectWorkspaces.moves.list"
            | "discussions.list"
            | "discussions.create"
            | "discussions.cancelCreation"
            | "threads.list"
            | "threads.subAgents.list"
            | "threads.open"
            | "threads.readReadonly"
            | "threads.readPage"
            | "threads.readActiveTurn"
            | "threads.resumeLive"
            | "threads.loadOlder"
            | "threads.recover"
            | "threads.create"
            | "threads.rename"
            | "threads.archive"
            | "threads.unarchive"
            | "threads.delete"
            | "threads.runtimeStatus.read"
            | "threads.updateComposerSettings"
            | "threads.goal.read"
            | "threads.goal.set"
            | "threads.goal.clear"
            | "threadPermissions.read"
            | "threadPermissions.change"
            | "browserPermissions.read"
            | "browserPermissions.change"
            | "browserPermissions.reload"
            | "thread.review"
            | "thread.compact"
            | "turn.start"
            | "turn.editLast"
            | "turn.steer"
            | "turn.interrupt"
            | "approval.respond"
    );
    standard
        || crate::native_docker::supports(method)
        || crate::native_remote_access::supports(method)
        || crate::native_git_operations::supports(method)
        || crate::native_workspace_files::supports(method)
        || crate::native_commit_message::supports(method)
        || native_plugins::supports(method)
        || matches!(method, "filePreview.open" | "filePreview.close")
}

/// Dispatches the worker-free application contract using explicit profile and source data.
fn execute(context: &Context, request: &Value) -> io::Result<Value> {
    let method = request["type"].as_str().unwrap_or_default();
    match method {
        "app.bootstrap" => bootstrap(context),
        method if crate::native_remote_access::supports(method) => {
            context.remote_access.as_ref().ok_or_else(|| invalid("Remote access is unavailable in this backend."))?
                .request(method, request, &context.cache)
        }
        "threads.readActiveTurn" => read_active_turn(context, request),
        "threads.resumeLive" => resume_live_thread(context, request),
        "debug" => context.debugger.execute(context, &request["action"]),
        "sources.list" => crate::native_source_detection::refresh_catalogue(context)
            .map(|(sources, _release)| sources),
        "sources.create" | "sources.update" | "sources.delete" => {
            crate::native_source_catalog::execute(context, request, method)
        }
        "sources.sync" => crate::native_source_sync::execute(context, request),
        "sources.resources.read" => crate::source_resources::read(context, request),
        "sources.codexRelease.check" | "sources.codexUpdate.apply" => {
            native_source_update::execute(context, request, method)
        }
        "sourcePermissions.read" | "sourcePermissions.change" => {
            crate::native_source_permissions::execute(
                context,
                request,
                method == "sourcePermissions.change",
            )
        }
        "projects.open" => crate::native_projects::open(context, request),
        "projects.clone" => crate::native_projects::clone_project(context, request),
        "projects.context.sync" => crate::native_project_context::sync(context, request),
        "discussions.list" | "discussions.create" | "discussions.cancelCreation" => {
            crate::native_discussions::execute(context, request, method)
        }
        "threadPermissions.read" | "threadPermissions.change" => {
            crate::native_thread_permissions::execute(
                context,
                request,
                method == "threadPermissions.change",
            )
        }
        "browserPermissions.read" | "browserPermissions.change" | "browserPermissions.reload" => {
            crate::native_browser_permissions::execute(context, request, method)
        }
        "projectWorkspaces.prepare" => {
            crate::native_command_launch::prepare(context, &request["input"])
        }
        "projectCommands.run" => crate::native_command_launch::run(context, request),
        "projectCommands.stop" => context.call(NativeCommand::StopRun {
            id: required(request, "runId")?.into(),
        }),
        "projectRules.list"
        | "projectRules.apply"
        | "projectRules.test"
        | "projectRules.restart" => crate::native_project_rules::execute(context, request, method),
        "project.trust" | "project.trust.dismiss" => crate::native_project_trust::execute(
            context,
            request,
            method == "project.trust.dismiss",
        ),
        "projectWorkspaces.move"
        | "projectWorkspaces.moves.reconcile"
        | "projectWorkspaces.remove"
        | "projectWorkspaces.removals.inspect"
        | "projectWorkspaces.removals.reconcile"
        | "projectWorkspaces.removals.cancel"
        | "projectWorkspaces.removals.retry"
        | "projectWorkspaces.lock.read"
        | "projectWorkspaces.lock.update"
        | "projectWorkspaces.relocate"
        | "projectWorkspaces.rename"
        | "projectWorkspaces.workStatus.update"
        | "projectWorkspaces.activity"
        | "projectWorkspaces.diskUsage.read"
        | "projectWorkspaces.changes.read" => {
            crate::native_worktree_lifecycle::execute(context, request, method)
        }
        "projectWorkspaces.create"
        | "projectWorkspaces.discover"
        | "projectWorkspaces.creations.reconcile" => {
            crate::native_worktrees::execute(context, request, method)
        }
        "sourceInstances.list" => snapshots(context, &Source::list(&context.cache)?),
        "sourceInstances.start" | "sourceInstances.restart" | "sourceInstances.stop" => {
            instance(context, request, method)
        }
        "models.list" => {
            let source = context.connect(None, false, false, false)?;
            models(context, &source)
        }
        "approval.respond" => {
            let id = required(request, "approvalId")?.to_owned();
            context.call(NativeCommand::Decide {
                id,
                decision: request["decision"].clone(),
            })
        }
        "projectWorkspaces.list" => {
            let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
            native_workspace::list(&database, required(request, "projectId")?)
                .map_err(io::Error::other)
        }
        "projectWorkspaces.creations.list"
        | "projectWorkspaces.removals.list"
        | "projectWorkspaces.moves.list" => {
            let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
            native_workspace::pending(&database, required(request, "projectId")?, method)
                .map_err(io::Error::other)
        }
        "git.version" => git_version(),
        "git.status" => native_tools::git_status(context, request),
        "files.search" | "skills.search" => native_project_search::search(context, request, method),
        method if native_plugins::supports(method) => {
            native_plugins::execute(context, request, method)
        }
        "filePreview.open" | "filePreview.close" => context.previews.execute(context, request),
        method if crate::native_commit_message::supports(method) => {
            crate::native_commit_message::execute(context, request, method)
        }
        method if crate::native_workspace_files::supports(method) => {
            crate::native_workspace_files::execute(context, request, method)
        }
        method if crate::native_git_operations::supports(method) => {
            crate::native_git_operations::execute(context, request, method)
        }
        "docker.compose.snapshot.read" => crate::native_compose::snapshot(context, request),
        "docker.compose.service.up"
        | "docker.compose.service.stop"
        | "docker.compose.service.restart"
        | "docker.compose.service.logs.read" => {
            crate::native_compose::service(context, request, method)
        }
        method if crate::native_docker::supports(method) => {
            crate::native_docker::execute(request, method)
        }
        "threads.workspace.select"
        | "threads.workspace.reconcile"
        | "projectWorkspaces.execution.reconcile" => {
            crate::native_workspace_switch::execute(context, request, method)
        }
        "usage.read" | "usage.history.read" | "usage.reset.consume" => {
            native_usage::execute(context, request, method)
        }
        "threads.workspace.history" | "threads.collaboration.list" => {
            native_desktop_reads::execute(context, request, method)
        }
        _ => native_chat::execute(context, request),
    }
}

/// Reads the local projection without starting or refetching from Codex.
pub(crate) fn read_active_turn(context: &Context, request: &Value) -> io::Result<Value> {
    let (thread_id, source_id, _) = live_thread_scope(context, request)?;
    let Some(source_id) = source_id else {
        return Ok(json!({"turn":null,"pendingApprovals":[]}));
    };
    context.call(NativeCommand::ReadActiveTurn {
        source_id,
        thread_id: thread_id.into(),
    })
}

/// Reads one command from the local projection without starting its source.
pub(crate) fn read_active_command(
    context: &Context,
    request: &Value,
    turn_id: &str,
    item_id: &str,
) -> io::Result<Value> {
    let (thread_id, source_id, _) = live_thread_scope(context, request)?;
    let Some(source_id) = source_id else {
        return Ok(Value::Null);
    };
    context.call(NativeCommand::ReadActiveCommand {
        source_id,
        thread_id: thread_id.into(),
        turn_id: turn_id.into(),
        item_id: item_id.into(),
    })
}

/// Replays retained events or reloads both history and the current conversation state.
pub(crate) fn resume_live_thread(context: &Context, request: &Value) -> io::Result<Value> {
    let (thread_id, source_id, indexed) = live_thread_scope(context, request)?;
    if !indexed {
        return Err(invalid("The conversation is unavailable."));
    }
    let source_id = source_id.ok_or_else(|| invalid("The conversation has no live source."))?;
    let after = &request["after"];
    if string(&after["streamId"]).is_none() || after["revision"].as_u64().is_none() {
        return Err(invalid("Expected a conversation live stream position."));
    }
    let replay = context.call(NativeCommand::ReplayLiveThread {
        source_id: source_id.clone(),
        thread_id: thread_id.into(),
        after: after.clone(),
    })?;
    if !replay.is_null() {
        return Ok(replay);
    }
    let history = crate::native_chat_history::read_page(
        context,
        &json!({"sourceId":source_id,"threadId":thread_id}),
    )?;
    let snapshot = context.call(NativeCommand::ReadActiveTurn {
        source_id,
        thread_id: thread_id.into(),
    })?;
    Ok(json!({"kind":"snapshot","history":history,"snapshot":snapshot}))
}

/// Checks the persisted source association before reading live data.
fn live_thread_scope<'request>(
    context: &Context, request: &'request Value
) -> io::Result<(&'request str, Option<String>, bool)> {
    let thread_id = required(request, "threadId")?;
    let source_hint = match request.get("sourceId") {
        Some(Value::Null) => None,
        _ => Some(required(request, "sourceId")?),
    };
    let db = cache_profile::read(&context.cache).map_err(io::Error::other)?;
    let stored = crate::native_profile::thread(&db, thread_id)?;
    let source_id = native_chat::thread_source(stored.as_ref(), source_hint)?.map(str::to_owned);
    Ok((thread_id, source_id, stored.is_some()))
}

/// Publishes cached navigation first, then reports readiness and models as the default source opens.
fn bootstrap(context: &Context) -> io::Result<Value> {
    let sources = Source::list(&context.cache)?;
    let [mut startup, projects] =
        application_catalog::bootstrap(&context.cache, &context.settings, &context.options)?;
    startup["settings"]["codexReleaseCheck"] =
        json!(native_source_update::cached_release(context)?);
    startup["sourceInstances"] = snapshots(context, &sources)?;
    startup["backendCapabilities"] = json!({
        "paginatedThreadHistory":true,"activeTurnSnapshot":true,"liveThreadReplay":true,
        "idempotentTurnSends":true,"remotePairing":context.remote_access.is_some()
    });
    context.emit(startup)?;
    if let Err(error) = context.debugger.bootstrap(context) {
        context.emit(json!({"type":"error","requestType":"debug","message":error.to_string()}))?;
    }
    context.emit(projects)?;
    let mut database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
    let groups = project_groups::Operation::List
        .execute(&mut database, &Value::Null)
        .map_err(|error| io::Error::other(error.to_string()))?;
    context.emit(json!({"type": "projectGroups.updated", "snapshot": groups}))?;
    context.emit(json!({"type": "connection.status", "status": "starting"}))?;
    match context.connect(None, false, false, false) {
        Ok(source) => {
            report_source_ready(context, &sources)?;
            context.emit(json!({"type": "connection.status", "status": "ready"}))?;
            if let Err(error) = models(context, &source) {
                context.emit(json!({"type": "error", "requestType": "models.list", "message": error.to_string()}))?;
            }
            native_usage::read(context, Some(&source.source_id), "bootstrap")?;
        }
        Err(error) => context.emit(
            json!({"type": "connection.status", "status": "error", "message": error.to_string()}),
        )?,
    }
    if !context.is_stopping()
        && let Err(error) = native_source_update::check_release(context, false)
    {
        context.emit(json!({"type":"error","requestType":"sources.codexRelease.check","message":error.to_string()}))?;
    }
    Ok(json!({"ok": true}))
}

/// Lists actual source states without starting their respective engines.
pub(crate) fn snapshots(context: &Context, sources: &[Source]) -> io::Result<Value> {
    context.call(NativeCommand::Snapshots(
        sources.iter().map(|source| source.id.clone()).collect(),
    ))
}

/// Owns explicit instance transitions and uses the existing result and event DTOs.
fn instance(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let id = required(request, "sourceId")?;
    let source = Source::select(&context.cache, Some(id), &context.settings)?;
    let force = request["force"] == true;
    if method == "sourceInstances.stop" {
        return context.stop_source(&source.id, force);
    }
    context.connect(Some(id), true, method == "sourceInstances.restart", force)?;
    let sources = Source::list(&context.cache)?;
    report_source_ready(context, &sources)?;
    Ok(snapshots(context, &[source])?[0].clone())
}

/// Promotes only sources that have confirmed their handshake on this connection.
pub(crate) fn report_source_ready(context: &Context, sources: &[Source]) -> io::Result<Value> {
    let release = native_source_update::cached_release(context)?;
    let snapshots = source_snapshots_with_release(context, sources, &release)?;
    context.emit(json!({"type": "sources.updated", "sources": snapshots,
        "defaultSourceId": context.settings["defaultSourceId"], "codexReleaseCheck":release}))?;
    Ok(snapshots)
}

/// Combines persisted metadata with runtime evidence for the UI's source selector.
pub(crate) fn source_snapshots(context: &Context, sources: &[Source]) -> io::Result<Value> {
    source_snapshots_with_release(
        context,
        sources,
        &native_source_update::cached_release(context)?,
    )
}

/// Uses one cached release snapshot for all sources in the same catalogue event.
pub(crate) fn source_snapshots_with_release(
    context: &Context,
    sources: &[Source],
    release: &ReleaseCheck,
) -> io::Result<Value> {
    let snapshots = snapshots(context, sources)?;
    let sources: Vec<_> = sources
        .iter()
        .zip(snapshots.as_array().into_iter().flatten())
        .map(|(source, instance)| {
            let mut snapshot = source.snapshot(&context.settings);
            if instance["phase"] == "ready" && snapshot["codex"]["status"] != "outdated" {
                snapshot["codex"]["status"] = json!("ready");
                snapshot["codex"]["message"] = Value::Null;
            } else if instance["phase"] == "error" {
                snapshot["codex"]["status"] = json!("unavailable");
                snapshot["codex"]["message"] = instance["error"].clone();
            }
            snapshot["codexUpdate"] =
                native_source_update::update_status(context, source, &snapshot["codex"], release);
            snapshot
        })
        .collect();
    Ok(json!(sources))
}

/// Consumes the normalized model catalogue while preserving opaque cursors and order.
fn models(context: &Context, source: &Connected<'_>) -> io::Result<Value> {
    let mut cursor = Value::Null;
    let mut seen = std::collections::BTreeSet::new();
    let mut models = Vec::new();
    loop {
        let page = source.call(
            "opencodex/models/list",
            json!({"pageSize": 100, "cursor": cursor}),
        )?;
        models.extend(page["models"].as_array().into_iter().flatten().cloned());
        cursor = page["nextCursor"].clone();
        if cursor.is_null() {
            break;
        }
        if !seen.insert(cursor.to_string()) {
            return Err(invalid("Codex repeated a model catalogue cursor."));
        }
    }
    context.emit(json!({"type": "models.updated", "models": models}))?;
    Ok(json!(models))
}

/// Detects the host's Git executable for the standard tool availability view.
fn git_version() -> io::Result<Value> {
    let mut command = native_tools::git_command();
    command.arg("--version");
    child_process::hide_window(&mut command);
    let output = command.output();
    let version = output
        .as_ref()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| std::str::from_utf8(&output.stdout).ok())
        .and_then(|stdout| stdout.trim().strip_prefix("git version "));
    let checked = ConnectionTime::now()?;
    Ok(
        json!({"status": if version.is_some() { "ready" } else { "unavailable" }, "version": version,
        "message": version.is_none().then_some("Git is unavailable on the host PATH."), "checkedAt": checked}),
    )
}

struct ConnectionTime;

impl ConnectionTime {
    /// Uses the existing SQLite date format for diagnostics that do not access the profile database.
    fn now() -> io::Result<String> {
        rusqlite::Connection::open_in_memory()
            .and_then(|db| {
                db.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')", [], |row| {
                    row.get(0)
                })
            })
            .map_err(io::Error::other)
    }
}

/// Reads a required request string while preserving original values and identity.
pub(crate) fn required<'a>(request: &'a Value, field: &str) -> io::Result<&'a str> {
    string(&request[field])
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("Expected {field}.")))
}

/// Signals application disconnection to all tasks using the local transport.
fn application_closed() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "The application connection closed.",
    )
}
