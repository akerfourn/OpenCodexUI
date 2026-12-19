use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::Connection;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_wire::invalid;
use crate::native_command_output::TerminalOutput;
use crate::native_git_worktrees::literal_directory;
use crate::native_runtime::Context;
use crate::project_commands::Command;

/// Identifies the physical checkout and its command lease.
pub(crate) struct CommandTarget {
    pub source: String,
    pub workspace: Option<String>,
    pub path: String,
    pub preparation: bool,
}

/// A captured command definition that keeps its source lease until the process exits.
pub(crate) struct CommandRun {
    pub id: String,
    pub target: CommandTarget,
    command: Command,
    started_at: String,
    log_path: Option<PathBuf>,
    log: Mutex<Option<File>>,
    finish: Mutex<Option<Finish>>,
    _guard: File,
}

struct Finish {
    status: &'static str,
    code: Option<i64>,
    date: String,
}

struct ActiveRun {
    run: Arc<CommandRun>,
    stopping: bool,
    stdout: TerminalOutput,
    stderr: TerminalOutput,
}

/// Owns source-correlated runs while their processes are alive.
#[derive(Default)]
pub(crate) struct CommandRuns {
    active: BTreeMap<String, ActiveRun>,
}

impl CommandRun {
    /// Captures the definition, checkout lease, and optional run log location.
    pub fn create(
        context: &Context,
        database: &Connection,
        command: Command,
        target: CommandTarget,
        guard: File,
    ) -> io::Result<Arc<Self>> {
        let id = Uuid::new_v4().to_string();
        let log_path = command
            .persist_logs
            .then(|| log_path(context, &command.project_id, &command.id, &id))
            .transpose()?;
        Ok(Arc::new(Self {
            id,
            command,
            target,
            started_at: timestamp(database)?,
            log_path,
            log: Mutex::new(None),
            finish: Mutex::new(None),
            _guard: guard,
        }))
    }

    /// Projects the last known state with the optional workspace used by the desktop.
    pub fn snapshot(&self) -> Value {
        let finish = self
            .finish
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut snapshot = json!({
            "sourceId":self.target.source,"cwd":self.target.path,"id":self.id,"projectId":self.command.project_id,
            "commandId":self.command.id,"processHandle":self.id,"command":self.command.command,"startedAt":self.started_at,
            "status":finish.as_ref().map_or("running",|value| value.status),"exitedAt":finish.as_ref().map(|value| &value.date),
            "exitCode":finish.as_ref().and_then(|value| value.code),"logPath":self.log_path
        });
        if let Some(workspace) = &self.target.workspace {
            snapshot["workspaceId"] = json!(workspace);
        }
        snapshot
    }

    /// Captures the expected PTY and working directory before dispatch.
    pub fn spawn_params(&self, argv: Vec<String>, environment: Option<Value>) -> Value {
        let mut params = json!({"argv":argv,"workingDirectory":self.target.path,"processHandle":self.id,
            "tty":true,"streamStdin":true,"streamStdoutStderr":true,"outputBytesCap":null,"timeoutMs":null});
        if let Some(environment) = environment {
            params["env"] = environment;
        }
        params
    }

    /// Opens a log only after the new run passes the concurrency check.
    fn open_log(&self) -> io::Result<()> {
        if let Some(path) = &self.log_path {
            let file = OpenOptions::new().write(true).create_new(true).open(path)?;
            *self.log.lock().unwrap_or_else(|error| error.into_inner()) = Some(file);
        }
        Ok(())
    }

    /// Applies the desktop's per-command limits and the preparation checkout reservation.
    fn conflicts_with(&self, other: &Self) -> bool {
        let same_checkout = self.target.source == other.target.source
            && (self.target.path == other.target.path
                || (self.target.workspace.is_some()
                    && self.target.workspace == other.target.workspace));
        if same_checkout && (self.target.preparation || other.target.preparation) {
            return true;
        }
        if self.command.id != other.command.id {
            return false;
        }
        match self.command.execution_mode.as_str() {
            "parallel" => false,
            "workspace" => same_checkout,
            _ => true,
        }
    }

    /// Emits a display delta and appends the optional log in arrival order.
    fn output(&self, stream: &str, delta: &str) -> Value {
        let mut log = self.log.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(log) = log.as_mut() {
            let output = if stream == "stderr" {
                delta
                    .split_inclusive('\n')
                    .map(|line| {
                        if line.trim_end_matches(['\r', '\n']).is_empty() {
                            line.to_owned()
                        } else {
                            format!("[stderr] {line}")
                        }
                    })
                    .collect()
            } else {
                delta.to_owned()
            };
            if let Err(error) = log.write_all(output.as_bytes()) {
                eprintln!("Could not append project command log: {error}");
            }
        }
        json!({"type":"projectCommand.output","projectId":self.command.project_id,"commandId":self.command.id,
            "runId":self.id,"stream":stream,"delta":delta})
    }

    /// Records a terminal state before projecting the exit event.
    fn complete(&self, status: &'static str, code: Option<i64>) -> Value {
        let date = Connection::open_in_memory()
            .map_err(io::Error::other)
            .and_then(|db| timestamp(&db))
            .unwrap_or_else(|_| self.started_at.clone());
        *self
            .finish
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Finish {
            status,
            code,
            date: date.clone(),
        });
        json!({"type":"projectCommand.exited","projectId":self.command.project_id,"commandId":self.command.id,
            "runId":self.id,"status":status,"exitCode":code,"exitedAt":date})
    }
}

impl ActiveRun {
    /// Projects a stream chunk without exposing terminal escapes or splitting Unicode characters.
    fn output(&mut self, stream: &str, bytes: &[u8]) -> Option<Value> {
        let decoder = match stream {
            "stdout" => &mut self.stdout,
            "stderr" => &mut self.stderr,
            _ => return None,
        };
        let delta = decoder.push(bytes);
        (!delta.is_empty()).then(|| self.run.output(stream, &delta))
    }

    /// Flushes the streams and records process exit or a connection diagnostic.
    fn finish(mut self, code: Option<i64>, diagnostic: Option<&str>) -> Vec<Value> {
        let mut events = Vec::new();
        for (stream, decoder) in [("stdout", &mut self.stdout), ("stderr", &mut self.stderr)] {
            let tail = decoder.finish();
            if !tail.is_empty() {
                events.push(self.run.output(stream, &tail));
            }
        }
        let status = if let Some(message) = diagnostic {
            events.push(self.run.output("stderr", &format!("{message}\n")));
            "failed"
        } else if self.stopping {
            "killed"
        } else if code == Some(0) {
            "exited"
        } else {
            "failed"
        };
        events.push(self.run.complete(status, code));
        events
    }
}

impl CommandRuns {
    /// Checks whether an acknowledgement can still change this run.
    pub fn contains(&self, id: &str) -> bool {
        self.active.contains_key(id)
    }

    /// Registers a run before output can arrive and checks its scheduling mode.
    pub fn insert(&mut self, run: Arc<CommandRun>) -> io::Result<Value> {
        if self
            .active
            .values()
            .any(|other| run.conflicts_with(&other.run))
        {
            let message = if run.target.preparation {
                "A conflicting preparation command is already running."
            } else {
                "This command is already running."
            };
            return Err(invalid(message));
        }
        run.open_log()?;
        let event = json!({"type":"projectCommand.started","projectId":run.command.project_id,"run":run.snapshot()});
        self.active.insert(
            run.id.clone(),
            ActiveRun {
                run,
                stopping: false,
                stdout: TerminalOutput::default(),
                stderr: TerminalOutput::default(),
            },
        );
        Ok(event)
    }

    /// Identifies an active source for readiness and shutdown decisions.
    pub fn busy(&self, source: &str) -> bool {
        self.active
            .values()
            .any(|active| active.run.target.source == source)
    }

    /// Resolves an explicit stop to the owning source once.
    pub fn stop(&mut self, id: &str) -> Option<String> {
        let active = self.active.get_mut(id)?;
        if active.stopping {
            return None;
        }
        active.stopping = true;
        Some(active.run.target.source.clone())
    }

    /// Keeps a still-running process controllable after a stop rejection.
    pub fn cancel_stop(&mut self, id: &str) {
        if let Some(active) = self.active.get_mut(id) {
            active.stopping = false;
        }
    }

    /// Ends a run whose source confirmed a launch failure or missing handle.
    pub fn failed(&mut self, id: &str, message: &str) -> Vec<Value> {
        self.active
            .remove(id)
            .map(|active| active.finish(None, Some(message)))
            .unwrap_or_default()
    }

    /// Releases the source's runs when its relay is stopped or disconnected.
    pub fn retire(&mut self, source: &str) -> Vec<Value> {
        let ids = self
            .active
            .iter()
            .filter_map(|(id, active)| (active.run.target.source == source).then(|| id.clone()))
            .collect::<Vec<_>>();
        let mut events = Vec::new();
        for id in ids {
            events.extend(self.failed(&id,
                "The Codex app-server connection closed before this process reported its exit status."));
        }
        events
    }

    /// Sends process notifications only to a run registered by their source.
    pub fn event(&mut self, source: &str, kind: &str, event: &Value) -> Vec<Value> {
        let Some(id) = event["processHandle"].as_str() else {
            return Vec::new();
        };
        let Some(active) = self
            .active
            .get_mut(id)
            .filter(|active| active.run.target.source == source)
        else {
            return Vec::new();
        };
        match kind {
            "process.output" => {
                let stream = event["stream"].as_str().unwrap_or_default();
                let Ok(bytes) = STANDARD.decode(event["deltaBase64"].as_str().unwrap_or_default())
                else {
                    return Vec::new();
                };
                active.output(stream, &bytes).into_iter().collect()
            }
            "process.exited" => {
                let mut events = Vec::new();
                for stream in ["stdout", "stderr"] {
                    if let Some(text) = event[stream].as_str().filter(|text| !text.is_empty()) {
                        events.extend(active.output(stream, text.as_bytes()));
                    }
                }
                let active = self.active.remove(id).expect("known active process");
                events.extend(active.finish(event["exitCode"].as_i64(), None));
                events
            }
            _ => Vec::new(),
        }
    }
}

/// Prepares the existing profile log directory without crossing directory links.
fn log_path(context: &Context, project: &str, command: &str, id: &str) -> io::Result<PathBuf> {
    let profile = context
        .cache
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| invalid("Expected an application profile."))?;
    let mut directory = profile.to_owned();
    for component in [
        "opencodexui-logs".to_owned(),
        log_segment(project),
        log_segment(command),
    ] {
        directory.push(component);
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        literal_directory(&directory)?;
    }
    Ok(directory.join(format!("{id}.log")))
}

/// Keeps log directories within the profile, including historically imported command IDs.
fn log_segment(value: &str) -> String {
    if matches!(value, "" | "." | "..") {
        return "_".into();
    }
    value
        .chars()
        .map(|part| {
            if part.is_ascii_alphanumeric() || matches!(part, '-' | '_' | '.') {
                part
            } else {
                '_'
            }
        })
        .collect()
}

/// Produces the app's existing timestamp wire representation.
fn timestamp(db: &Connection) -> io::Result<String> {
    db.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
        row.get(0)
    })
    .map_err(io::Error::other)
}
