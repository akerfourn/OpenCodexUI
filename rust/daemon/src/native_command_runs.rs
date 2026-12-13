use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_wire::invalid;
use crate::native_git_worktrees::literal_directory;
use crate::native_profile::write_connection;
use crate::native_runtime::{Connected, Context, required};
use crate::native_workspace::snapshot;
use crate::native_worktree_activity::source_guard;
use crate::native_worktrees::find_primary;
use crate::source_files;
use crate::source_paths::SourcePaths;

/// One confirmed command run with a lease held until the source reports its exit.
pub(crate) struct CommandRun {
    pub id: String,
    pub source: String,
    pub project: String,
    pub workspace: String,
    command_id: String,
    script: String,
    mode: String,
    path: String,
    started_at: String,
    log_path: Option<PathBuf>,
    log: Option<Mutex<File>>,
    finish: Mutex<Option<Finish>>,
    _guard: File,
}

struct Finish {
    status: &'static str,
    code: Option<i64>,
    date: String,
}

/// Owns source-correlated runs while their processes are alive.
#[derive(Default)]
pub(crate) struct CommandRuns {
    active: BTreeMap<String, (Arc<CommandRun>, bool)>,
}

/// Lists existing command definitions for the workspace preparation dialog.
pub(crate) fn list(context: &Context, request: &Value) -> io::Result<Value> {
    let db = crate::cache_profile::read(&context.cache).map_err(io::Error::other)?;
    let project = required(request, "projectId")?;
    let mut statement = db
        .prepare(
            "SELECT id,name,command,execution_mode,persist_logs,created_at,
        updated_at,group_name,is_favorite,COALESCE(sort_order,0) FROM project_commands
        WHERE project_id=? ORDER BY sort_order,created_at,id",
        )
        .map_err(io::Error::other)?;
    let rows = statement.query_map([project], |row| {
        Ok(json!({"id":row.get::<_,String>(0)?,"projectId":project,
            "name":row.get::<_,String>(1)?,"command":row.get::<_,String>(2)?,"executionMode":row.get::<_,String>(3)?,
            "persistLogs":row.get::<_,bool>(4)?,"createdAt":row.get::<_,String>(5)?,"updatedAt":row.get::<_,String>(6)?,
            "groupName":row.get::<_,Option<String>>(7)?,"isFavorite":row.get::<_,bool>(8)?,"sortOrder":row.get::<_,i64>(9)?}))
    }).map_err(io::Error::other)?;
    rows.collect::<Result<Vec<_>, _>>()
        .map(Value::Array)
        .map_err(io::Error::other)
}

/// Starts only the saved preparation command whose exact contents were reviewed.
pub(crate) fn prepare(context: &Context, input: &Value) -> io::Result<Value> {
    let project = required(input, "projectId")?;
    let source = required(input, "sourceId")?;
    let workspace = required(input, "workspaceId")?;
    let path = required(input, "workspacePath")?;
    let db = write_connection(&context.cache)?;
    let (_, root) = find_primary(&db, project, source)?;
    let guard = source_guard(context, source, false)?;
    let client = context.connect(Some(source), false, false, false)?;
    source_files::literal_directory(&client, path)?;
    source_files::literal_directory(&client, &root)?;
    let config = client.call("opencodex/config/read", json!({"workingDirectory":root}))?;
    if !client.paths.trusted(&config["config"]["projects"], &root) {
        return Err(invalid(
            "Trust the project in Codex before running its preparation command.",
        ));
    }
    let reviewed = &input["command"];
    let command = reviewed_command(&db, project, source, workspace, path, reviewed)?;
    let argv = shell(&client, path, required(&command, "command")?)?;
    // Shell discovery can take time. Revalidate path, project and command before launching.
    if find_primary(&db, project, source)?.1 != root {
        return Err(invalid("The workspace preparation project changed."));
    }
    reviewed_command(&db, project, source, workspace, path, reviewed)?;
    let id = Uuid::new_v4().to_string();
    let (log_path, log) = if command["persistLogs"] == true {
        let (path, file) = create_log(context, project, required(&command, "id")?, &id)?;
        (Some(path), Some(Mutex::new(file)))
    } else {
        (None, None)
    };
    let run = Arc::new(CommandRun {
        id,
        source: source.into(),
        project: project.into(),
        workspace: workspace.into(),
        command_id: required(&command, "id")?.into(),
        script: required(&command, "command")?.into(),
        path: path.into(),
        mode: required(&command, "executionMode")?.into(),
        started_at: timestamp(&db)?,
        log_path,
        log,
        finish: Mutex::new(None),
        _guard: guard,
    });
    client.start_command(run, argv)
}

/// Verifies catalogue ownership and rejects edits made after the confirmation dialog opened.
fn reviewed_command(
    db: &Connection,
    project: &str,
    source: &str,
    workspace: &str,
    path: &str,
    reviewed: &Value,
) -> io::Result<Value> {
    let entry = snapshot(db, workspace)?;
    if entry["projectId"] != project
        || entry["sourceId"] != source
        || entry["path"] != path
        || !entry["removedAt"].is_null()
        || entry["removalPending"] == true
        || entry["movePending"] == true
    {
        return Err(invalid(
            "Workspace preparation context changed. Reopen its confirmation dialog.",
        ));
    }
    let id = required(reviewed, "id")?;
    let command = db
        .query_row(
            "SELECT c.name,c.command,c.execution_mode,c.persist_logs,c.updated_at
        FROM project_commands c JOIN projects p ON p.id=c.project_id
        WHERE p.id=?1 AND p.source_id=?2 AND c.id=?3
        AND json_extract(p.preferences_json,'$.workspacePreparation.commandId')=c.id",
            params![project, source, id],
            |row| {
                Ok(json!({"id":id,"name":row.get::<_,String>(0)?,
            "command":row.get::<_,String>(1)?,"executionMode":row.get::<_,String>(2)?,
            "persistLogs":row.get::<_,bool>(3)?,"updatedAt":row.get::<_,String>(4)?}))
            },
        )
        .map_err(|error| {
            if matches!(error, rusqlite::Error::QueryReturnedNoRows) {
                return invalid("The configured preparation command changed.");
            }
            io::Error::other(error)
        })?;
    if [
        "id",
        "name",
        "command",
        "executionMode",
        "persistLogs",
        "updatedAt",
    ]
    .iter()
    .any(|key| command.get(key) != reviewed.get(key))
    {
        return Err(invalid(
            "The preparation command changed. Review its current contents before running it.",
        ));
    }
    Ok(command)
}

/// Uses the source's supported shell and never retries the actual command under another shell.
fn shell(_client: &Connected<'_>, _path: &str, script: &str) -> io::Result<Vec<String>> {
    let script = script.trim();
    if script.is_empty() || script.contains('\0') {
        return Err(invalid(
            "A preparation command must contain a valid script.",
        ));
    }
    if _client.paths == SourcePaths::Posix {
        return Ok(["sh", "-lc", script].map(str::to_owned).to_vec());
    }
    #[cfg(windows)]
    {
        let probe = _client.call("opencodex/command/exec",json!({
            "argv":["where.exe","/q","$PATH:pwsh.exe"],"workingDirectory":_path,"timeoutMs":5_000
        }))?;
        let shell = match probe["exitCode"].as_i64() {
            Some(0) => "pwsh.exe",
            Some(1) => "powershell.exe",
            _ => return Err(invalid("Unable to detect PowerShell on this source.")),
        };
        let script = format!(
            "{script}\nif (-not $?) {{\n  if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {{ exit $LASTEXITCODE }}\n  exit 1\n}}\nexit 0"
        );
        let encoded = STANDARD.encode(
            script
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        Ok([
            shell,
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-OutputFormat",
            "Text",
            "-EncodedCommand",
            &encoded,
        ]
        .map(str::to_owned)
        .to_vec())
    }
    #[cfg(not(windows))]
    {
        Ok(["sh", "-lc", script].map(str::to_owned).to_vec())
    }
}

/// Creates the existing project command log layout with a unique run file.
fn create_log(
    context: &Context,
    project: &str,
    command: &str,
    id: &str,
) -> io::Result<(PathBuf, File)> {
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
    let path = directory.join(format!("{id}.log"));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    Ok((path, file))
}

/// Preserves established log names while preventing reserved directory segments.
fn log_segment(value: &str) -> String {
    if matches!(value, "" | "." | "..") {
        return "_".into();
    }
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

impl CommandRun {
    /// Projects the existing command run DTO even if the process exited before spawn acknowledged.
    pub fn snapshot(&self) -> Value {
        let finish = self
            .finish
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        json!({"workspaceId":self.workspace,"sourceId":self.source,"cwd":self.path,"id":self.id,"projectId":self.project,
            "commandId":self.command_id,"processHandle":self.id,"command":self.script,"startedAt":self.started_at,
            "status":finish.as_ref().map_or("running",|value| value.status),"exitedAt":finish.as_ref().map(|value| &value.date),
            "exitCode":finish.as_ref().and_then(|value| value.code),"logPath":self.log_path})
    }

    /// Captures the expected PTY and working directory before dispatch.
    pub fn spawn_params(&self, argv: Vec<String>) -> Value {
        json!({"argv":argv,"workingDirectory":self.path,"processHandle":self.id,
            "tty":true,"streamStdin":true,"streamStdoutStderr":true,"outputBytesCap":null,"timeoutMs":null})
    }

    /// Emits existing command output events and appends the optional log in order.
    fn output(&self, stream: &str, delta: &str) -> Value {
        if let Some(log) = &self.log {
            let mut log = log.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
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
        json!({"type":"projectCommand.output","projectId":self.project,"commandId":self.command_id,
            "runId":self.id,"stream":stream,"delta":delta})
    }

    /// Records a confirmed terminal state before projecting the exit event.
    fn complete(&self, status: &'static str, code: Option<i64>) -> Value {
        let date = Connection::open_in_memory()
            .map_err(io::Error::other)
            .and_then(|db| timestamp(&db))
            .unwrap_or_else(|_| self.started_at.clone());
        *self
            .finish
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Finish {
            status,
            code,
            date: date.clone(),
        });
        json!({"type":"projectCommand.exited","projectId":self.project,"commandId":self.command_id,
            "runId":self.id,"status":status,"exitCode":code,"exitedAt":date})
    }
}

impl CommandRuns {
    /// Registers the run before source output can arrive and enforces the reviewed concurrency mode.
    pub fn insert(&mut self, run: Arc<CommandRun>) -> io::Result<Value> {
        if self.active.values().any(|(other, _)| {
            other.source == run.source
                && (other.workspace == run.workspace
                    || (other.command_id == run.command_id
                        && (other.mode == "project" || run.mode == "project")))
        }) {
            return Err(invalid(
                "A conflicting preparation command is already running.",
            ));
        }
        let event =
            json!({"type":"projectCommand.started","projectId":run.project,"run":run.snapshot()});
        self.active.insert(run.id.clone(), (run, false));
        Ok(event)
    }

    /// Identifies an active source for readiness and shutdown decisions.
    pub fn busy(&self, source: &str) -> bool {
        self.active.values().any(|(run, _)| run.source == source)
    }

    /// Routes an explicit stop to the owning source and recorded process handle.
    pub fn stop(&mut self, id: &str) -> Option<String> {
        let (run, stopping) = self.active.get_mut(id)?;
        *stopping = true;
        Some(run.source.clone())
    }

    /// Fails an observed launch rejection and releases the protected workspace.
    pub fn rejected(&mut self, id: &str, source: &str) -> Option<Value> {
        self.active
            .get(id)
            .filter(|(run, _)| run.source == source)?;
        self.active
            .remove(id)
            .map(|(run, _)| run.complete("failed", None))
    }

    /// Releases the source's runs when its relay is stopped or disconnected.
    pub fn retire(&mut self, source: &str) -> Vec<Value> {
        let mut events = Vec::new();
        self.active.retain(|_, (run, stopping)| {
            if run.source != source {
                return true;
            }
            events.push(run.complete(if *stopping { "killed" } else { "failed" }, None));
            false
        });
        events
    }

    /// Maps process events only to the matching registered source and command run.
    pub fn event(&mut self, source: &str, kind: &str, event: &Value) -> Vec<Value> {
        let Some(id) = event["processHandle"].as_str() else {
            return Vec::new();
        };
        let Some((run, stopping)) = self.active.get(id).filter(|(run, _)| run.source == source)
        else {
            return Vec::new();
        };
        match kind {
            "process.output" => {
                let stream = match event["stream"].as_str() {
                    Some(stream @ ("stdout" | "stderr")) => stream,
                    _ => return Vec::new(),
                };
                let Ok(bytes) = STANDARD.decode(event["deltaBase64"].as_str().unwrap_or_default())
                else {
                    return Vec::new();
                };
                vec![run.output(stream, &String::from_utf8_lossy(&bytes))]
            }
            "process.exited" => {
                let mut events = Vec::new();
                for stream in ["stdout", "stderr"] {
                    if let Some(text) = event[stream].as_str().filter(|text| !text.is_empty()) {
                        events.push(run.output(stream, text));
                    }
                }
                let code = event["exitCode"].as_i64();
                let status = if *stopping {
                    "killed"
                } else if code == Some(0) {
                    "exited"
                } else {
                    "failed"
                };
                events.push(run.complete(status, code));
                self.active.remove(id);
                events
            }
            _ => Vec::new(),
        }
    }
}

/// Produces the app's existing timestamp wire representation.
fn timestamp(db: &Connection) -> io::Result<String> {
    db.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
        row.get(0)
    })
    .map_err(io::Error::other)
}
