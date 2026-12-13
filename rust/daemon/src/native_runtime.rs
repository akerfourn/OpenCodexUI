use std::io;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

use serde_json::{Value, json};

use crate::application_catalog::{self, Source};
use crate::application_wire::{Endpoint, Incoming, invalid, response};
use crate::native_command_runs::CommandRun;
use crate::native_profile::string;
use crate::native_sessions::{CALL_TIMEOUT, NativeCall, NativeCommand};
use crate::source_paths::SourcePaths;
use crate::{
    cache_profile, child_process, native_chat, native_desktop_reads, native_tools,
    native_workspace, project_groups,
};

const MAX_TASKS: usize = 32;

/// Runs application-level work on Rust threads while the connection loop routes source frames.
#[derive(Default)]
pub(crate) struct NativeRuntime {
    tasks: Vec<JoinHandle<()>>,
    maintenance: Option<JoinHandle<()>>,
    histories: Arc<crate::native_chat_history::Histories>,
}

/// The immutable profile settings and explicit application connection captured for one request.
pub(crate) struct Context {
    pub cache: PathBuf,
    pub settings: Value,
    pub options: Value,
    pub incoming: mpsc::SyncSender<Incoming>,
    pub histories: Arc<crate::native_chat_history::Histories>,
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
    /// Shares pagination state only within this application connection.
    pub fn histories(&self) -> Arc<crate::native_chat_history::Histories> {
        self.histories.clone()
    }

    /// Bounds supervised work and sends exactly one correlated response for each accepted task.
    pub fn submit(&mut self, id: u64, request: Value, context: Context) -> io::Result<()> {
        self.tasks.retain(|task| !task.is_finished());
        if self.tasks.len() == MAX_TASKS {
            return Err(io::Error::other("The daemon application queue is full."));
        }
        self.tasks.push(
            thread::Builder::new()
                .name("native-application".into())
                .spawn(move || {
                    let result = execute(&context, &request);
                    let reply = match result {
                        Ok(value) => response(id, Ok(Some(value))),
                        Err(error) => response(id, Err(&error.to_string())),
                    };
                    let _ = context.output(reply);
                })?,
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

    /// Lets outstanding calls settle after the engine and application mailbox close.
    pub fn join(self) -> io::Result<()> {
        let mut result = Ok(());
        for task in self.tasks.into_iter().chain(self.maintenance) {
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
        let paths = SourcePaths::for_kind(&source.kind)?;
        let result = self.call(NativeCommand::Connect {
            source: source.clone(),
            explicit,
            restart,
            force,
        })?;
        let generation = result["generation"]
            .as_u64()
            .ok_or_else(|| invalid("Codex did not open a native session."))?;
        if source.is_remote() && result["opened"] == true {
            crate::native_source_catalog::record_connection(&self.cache, &source)?;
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
        let source = Arc::new(Source::select(
            &self.cache,
            Some(source_id),
            &self.settings,
        )?);
        let paths = SourcePaths::for_kind(&source.kind)?;
        let result = self.call(NativeCommand::Ready {
            source_id: source_id.into(),
        })?;
        Ok(result.as_u64().map(|generation| Connected {
            context: self,
            configured_source: source,
            source_id: source_id.into(),
            paths,
            generation,
            codex_home: None,
        }))
    }

    /// Stops a source before modifying its persisted connection identity.
    pub fn stop_source(&self, source_id: &str, force: bool) -> io::Result<Value> {
        self.call(NativeCommand::Stop {
            source_id: source_id.into(),
            force,
        })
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
        self.context.call(NativeCommand::Rpc {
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
        let handle = format!("opencodex-daemon-{}", uuid::Uuid::new_v4());
        let exit = self.context.enqueue(NativeCommand::WatchProcess {
            source_id: self.source_id.clone(),
            generation: self.generation,
            handle: handle.clone(),
        })?;
        if let Err(error) = self.call(
            "opencodex/process/spawn",
            json!({
                "argv": argv, "workingDirectory":path, "processHandle": handle,
                "timeoutMs": timeout_ms, "outputBytesCap": output_bytes_cap, "streamStdoutStderr":false
            }),
        ) {
            let _ = self.context.call(NativeCommand::ForgetProcess {
                source_id: self.source_id.clone(),
                handle,
            });
            return Err(error);
        }
        await_reply(exit)
    }

    /// Registers live output before launching the reviewed command on its owning source.
    pub fn start_command(&self, run: Arc<CommandRun>, argv: Vec<String>) -> io::Result<Value> {
        self.context.call(NativeCommand::StartRun {
            generation: self.generation,
            run: run.clone(),
        })?;
        if let Err(error) = self.call("opencodex/process/spawn", run.spawn_params(argv)) {
            if error.kind() == io::ErrorKind::InvalidInput {
                let _ = self.context.call(NativeCommand::RejectRun {
                    source_id: self.source_id.clone(),
                    id: run.id.clone(),
                });
            }
            return Err(error);
        }
        Ok(run.snapshot())
    }
}

/// Preserves the distinction between an observed rejection and a transport timeout.
fn await_reply(result: mpsc::Receiver<io::Result<Value>>) -> io::Result<Value> {
    result
        .recv_timeout(CALL_TIMEOUT)
        .map_err(|error| match error {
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
            | "projectCommands.list"
            | "projectCommands.stop"
            | "models.list"
            | "git.version"
            | "git.status"
            | "git.tags"
            | "workspaceFiles.read"
            | "workspaceFiles.check"
            | "docker.compose.snapshot.read"
            | "usage.read"
            | "messageRendering.read"
            | "threads.workspace.history"
            | "threads.workspace.select"
            | "threads.workspace.reconcile"
            | "threads.collaboration.list"
            | "projectGoals.list"
            | "sourceInstances.list"
            | "sourceInstances.start"
            | "sourceInstances.stop"
            | "sourceInstances.restart"
            | "sources.create"
            | "sources.update"
            | "sources.delete"
            | "sources.sync"
            | "projectWorkspaces.list"
            | "projectWorkspaces.creations.list"
            | "projectWorkspaces.removals.list"
            | "projectWorkspaces.moves.list"
            | "threads.list"
            | "threads.open"
            | "threads.readReadonly"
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
            | "turn.start"
            | "turn.editLast"
            | "turn.steer"
            | "turn.interrupt"
            | "approval.respond"
    );
    standard || crate::native_git_operations::supports(method)
}

/// Dispatches the worker-free application contract using explicit profile and source data.
fn execute(context: &Context, request: &Value) -> io::Result<Value> {
    let method = request["type"].as_str().unwrap_or_default();
    match method {
        "app.bootstrap" => bootstrap(context),
        "sources.list" => source_snapshots(context, &Source::list(&context.cache)?),
        "sources.create" | "sources.update" | "sources.delete" => {
            crate::native_source_catalog::execute(context, request, method)
        }
        "sources.sync" => crate::native_source_sync::execute(context, request),
        "projects.open" => crate::native_projects::open(context, request),
        "projectWorkspaces.prepare" => {
            crate::native_command_runs::prepare(context, &request["input"])
        }
        "projectCommands.list" => crate::native_command_runs::list(context, request),
        "projectCommands.stop" => context.call(NativeCommand::StopRun {
            id: required(request, "runId")?.into(),
        }),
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
        "git.tags" => native_tools::git_tags(context, request),
        "workspaceFiles.read" | "workspaceFiles.check" => {
            crate::native_workspace_text::execute(context, request, method)
        }
        method if crate::native_git_operations::supports(method) => {
            crate::native_git_operations::execute(context, request, method)
        }
        "docker.compose.snapshot.read" => crate::native_compose::snapshot(context, request),
        "threads.workspace.select"
        | "threads.workspace.reconcile"
        | "projectWorkspaces.execution.reconcile" => {
            crate::native_workspace_switch::execute(context, request, method)
        }
        "usage.read"
        | "messageRendering.read"
        | "threads.workspace.history"
        | "threads.collaboration.list"
        | "projectGoals.list" => native_desktop_reads::execute(context, request, method),
        _ => native_chat::execute(context, request),
    }
}

/// Publishes cached navigation first, then reports readiness and models as the default source opens.
fn bootstrap(context: &Context) -> io::Result<Value> {
    let sources = Source::list(&context.cache)?;
    let [mut startup, projects] =
        application_catalog::bootstrap(&context.cache, &context.settings, &context.options)?;
    startup["sourceInstances"] = snapshots(context, &sources)?;
    context.emit(startup)?;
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
            native_desktop_reads::usage(context, &database, Some(&source.source_id))?;
        }
        Err(error) => context.emit(
            json!({"type": "connection.status", "status": "error", "message": error.to_string()}),
        )?,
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
pub(crate) fn report_source_ready(context: &Context, sources: &[Source]) -> io::Result<()> {
    context.emit(
        json!({"type": "sources.updated", "sources": source_snapshots(context, sources)?,
        "defaultSourceId": context.settings["defaultSourceId"]}),
    )
}

/// Combines persisted metadata with runtime evidence for the UI's source selector.
pub(crate) fn source_snapshots(context: &Context, sources: &[Source]) -> io::Result<Value> {
    let snapshots = snapshots(context, sources)?;
    let sources: Vec<_> = sources
        .iter()
        .zip(snapshots.as_array().into_iter().flatten())
        .map(|(source, instance)| {
            let mut snapshot = source.snapshot(&context.settings);
            if instance["phase"] == "ready" {
                snapshot["codex"]["status"] = json!("ready");
                snapshot["codex"]["message"] = Value::Null;
            } else if instance["phase"] == "error" {
                snapshot["codex"]["status"] = json!("unavailable");
                snapshot["codex"]["message"] = instance["error"].clone();
            }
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
