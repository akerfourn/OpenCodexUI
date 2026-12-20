use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::child_process;
use crate::native_runtime::{Connected, required};

pub(crate) const INVENTORY: &[&str] =
    &["container", "ls", "--all", "--no-trunc", "--format", "json"];
const VERSION: &str = r#"{"clientVersion":{{json .Client.Version}},"serverVersion":{{json .Server.Version}},"serverApiVersion":{{json .Server.APIVersion}}}"#;
const OUTPUT_CAP: usize = 2_000_000;
const LOG_LIMIT: usize = 250_000;

/// Matches host operations independently of any project or initialized Codex source.
pub(crate) fn supports(method: &str) -> bool {
    matches!(
        method,
        "docker.host.snapshot.read"
            | "docker.host.container.start"
            | "docker.host.container.stop"
            | "docker.host.container.restart"
            | "docker.host.container.logs.read"
    )
}

/// Runs the Home Docker actions in the desktop host's current Docker context.
pub(crate) fn execute(request: &Value, method: &str) -> io::Result<Value> {
    if method == "docker.host.snapshot.read" {
        return Ok(host_snapshot());
    }
    let container = identifier(request, "containerId")?;
    let action = match method {
        "docker.host.container.start" => "start",
        "docker.host.container.stop" => "stop",
        "docker.host.container.restart" => "restart",
        "docker.host.container.logs.read" => return host_logs(request, container),
        _ => unreachable!("checked Docker host route"),
    };
    run_host(action, &["container", action, container], 60_000)
        .map_err(|error| error.action("Docker", action))?;
    Ok(json!({"ok":true}))
}

/// Reads host engine availability before interpreting the container's display data.
fn host_snapshot() -> Value {
    match host_inventory() {
        Ok((availability, containers)) => {
            json!({"availability":availability,"containers":containers})
        }
        Err(failure) => json!({"availability":failure.availability(),"containers":[]}),
    }
}

/// Allows an absent CLI or an inaccessible daemon to remain a normal Home state.
fn host_inventory() -> Result<(Value, Vec<Value>), Failure> {
    let version = run_host("docker-version", &["version", "--format", VERSION], 10_000)?
        .complete_stdout("docker-version")?;
    let availability = version_fields(&version).map_err(|_| Failure::unknown("docker-version"))?;
    let listed =
        run_host("container-list", INVENTORY, 15_000)?.complete_stdout("container-list")?;
    let containers = records(&listed, "container-list")?
        .iter()
        .map(host_container)
        .collect::<io::Result<Vec<_>>>()
        .map_err(|_| Failure::unknown("container-list"))?;
    Ok((availability, containers))
}

/// Retains the normal host version fields reported to the settings and Home views.
fn version_fields(output: &str) -> io::Result<Value> {
    let value: Value = serde_json::from_str(output).map_err(io::Error::other)?;
    Ok(
        json!({"available":true,"clientVersion":required(&value,"clientVersion")?,
        "serverVersion":required(&value,"serverVersion")?,"serverApiVersion":required(&value,"serverApiVersion")?}),
    )
}

/// Exposes container names, states and ports through the existing desktop DTO.
fn host_container(row: &Value) -> io::Result<Value> {
    Ok(
        json!({"id":required(row,"ID")?,"name":required(row,"Names")?,
        "image":required(row,"Image")?,"state":required(row,"State")?,
        "status":row["Status"].as_str().unwrap_or_default(),"ports":row["Ports"].as_str().unwrap_or_default()}),
    )
}

/// Returns one bounded host container log tail.
fn host_logs(request: &Value, container: &str) -> io::Result<Value> {
    let tail = log_tail(request)?.to_string();
    let output = run_host(
        "container-logs",
        &["container", "logs", "--tail", &tail, container],
        30_000,
    )
    .map_err(|error| error.action("Docker", "logs"))?;
    let mut reply = output.logs();
    reply["containerId"] = json!(container);
    Ok(reply)
}

/// Uses the installed Docker CLI and preserves its inherited host context.
fn run_host(operation: &'static str, args: &[&str], timeout_ms: u64) -> Result<Output, Failure> {
    let mut command = Command::new(host_program());
    command.args(args);
    let result = child_process::capture(command, Duration::from_millis(timeout_ms), OUTPUT_CAP)
        .map_err(|error| Failure::io(operation, error))?;
    let stdout = String::from_utf8_lossy(&result.stdout.bytes).into_owned();
    let stderr = String::from_utf8_lossy(&result.stderr.bytes).into_owned();
    if !result.status.success() {
        return Err(Failure::exit(
            operation,
            result.status.code().map(i64::from),
            &stdout,
            &stderr,
        ));
    }
    Ok(Output {
        stdout,
        stderr,
        stdout_capped: result.stdout.truncated,
        stderr_capped: result.stderr.truncated,
    })
}

/// Locates Docker Desktop on Windows when its CLI directory is missing from the shell path.
fn host_program() -> PathBuf {
    if cfg!(windows) {
        let locations = std::env::var_os("PATH")
            .into_iter()
            .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
            .chain(
                std::env::var_os("ProgramFiles")
                    .map(|path| PathBuf::from(path).join("Docker/Docker/resources/bin")),
            );
        if let Some(program) = locations
            .filter(|path| path.is_absolute())
            .map(|path| path.join("docker.exe"))
            .find(|path| path.is_file())
        {
            return program;
        }
    }
    PathBuf::from("docker")
}

/// Executes one Compose operation on the source that owns the checked-out files.
pub(crate) fn run_source(
    client: &Connected<'_>,
    path: &str,
    operation: &'static str,
    args: &[&str],
    timeout_ms: u64,
) -> Result<Output, Failure> {
    let argv: Vec<_> = std::iter::once("docker")
        .chain(args.iter().copied())
        .collect();
    let result = client
        .process_with_output_cap(path, &argv, timeout_ms, OUTPUT_CAP)
        .map_err(|error| Failure::io(operation, error))?;
    let stdout = result["stdout"].as_str().unwrap_or_default();
    let stderr = result["stderr"].as_str().unwrap_or_default();
    let code = result["exitCode"].as_i64();
    if code != Some(0) {
        return Err(Failure::exit(operation, code, stdout, stderr));
    }
    if !result["stdout"].is_string() || !result["stderr"].is_string() {
        return Err(Failure::unknown(operation));
    }
    Ok(Output {
        stdout: stdout.into(),
        stderr: stderr.into(),
        stdout_capped: result["stdoutCapReached"] != false,
        stderr_capped: result["stderrCapReached"] != false,
    })
}

/// Parses the JSON Lines and array inventory encodings emitted by different Docker versions.
pub(crate) fn records(output: &str, operation: &'static str) -> Result<Vec<Value>, Failure> {
    let result = if output.trim_start().starts_with('[') {
        serde_json::from_str(output)
    } else {
        output
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(serde_json::from_str)
            .collect()
    };
    result.map_err(|_| Failure::unknown(operation))
}

/// Validates a CLI positional identifier independently from its command arguments.
pub(crate) fn identifier<'a>(request: &'a Value, field: &str) -> io::Result<&'a str> {
    let value = required(request, field)?;
    if value.starts_with('-') || value.contains(['\n', '\r', '\0']) {
        return Err(invalid("Expected a literal Docker identifier."));
    }
    Ok(value)
}

/// Keeps the tail range identical for Home and Compose logs.
pub(crate) fn log_tail(request: &Value) -> io::Result<u64> {
    if request["tail"].is_null() {
        return Ok(200);
    }
    request["tail"]
        .as_u64()
        .filter(|tail| (1..=2000).contains(tail))
        .ok_or_else(|| invalid("Docker log tail must be between 1 and 2000."))
}

/// Owns command output before it is projected as a complete inventory or a bounded log.
pub(crate) struct Output {
    stdout: String,
    stderr: String,
    stdout_capped: bool,
    stderr_capped: bool,
}

impl Output {
    /// Rejects truncated inventories rather than presenting them as authoritative state.
    pub fn complete_stdout(self, operation: &'static str) -> Result<String, Failure> {
        if self.stdout_capped {
            return Err(Failure::unknown(operation));
        }
        Ok(self.stdout)
    }

    /// Marks truncation reported by either the engine or the desktop protocol bounds.
    pub fn logs(&self) -> Value {
        let stdout = suffix(&self.stdout);
        let stderr = suffix(&self.stderr);
        json!({"stdout":stdout,"stderr":stderr,
            "stdoutTruncated":self.stdout_capped || stdout.len() != self.stdout.len(),
            "stderrTruncated":self.stderr_capped || stderr.len() != self.stderr.len()})
    }
}

/// Bounds the end of one log stream by the desktop's UTF-16 character budget.
fn suffix(text: &str) -> &str {
    let mut length = 0;
    for (offset, character) in text.char_indices().rev() {
        length += character.len_utf16();
        if length > LOG_LIMIT {
            return &text[offset + character.len_utf8()..];
        }
    }
    text
}

/// Retains only the diagnostics that may be displayed or logged by the application.
pub(crate) struct Failure {
    operation: &'static str,
    reason: &'static str,
    exit_code: Option<i64>,
    code: Option<i32>,
}

impl Failure {
    /// Represents unrelated or malformed process output without carrying its contents.
    pub fn unknown(operation: &'static str) -> Self {
        Self {
            operation,
            reason: "unknown",
            exit_code: None,
            code: None,
        }
    }

    /// Identifies known process-launch failures without exposing command details.
    pub fn io(operation: &'static str, error: io::Error) -> Self {
        let reason = match error.kind() {
            io::ErrorKind::NotFound => "cli-missing",
            io::ErrorKind::PermissionDenied => "permission-denied",
            _ => classify(&error.to_string()),
        };
        Self {
            operation,
            reason,
            exit_code: None,
            code: error.raw_os_error(),
        }
    }

    /// Reduces failed CLI output to a known class, exit code and operation name.
    fn exit(operation: &'static str, exit_code: Option<i64>, stdout: &str, stderr: &str) -> Self {
        let reason = classify(stderr);
        let reason = if reason == "unknown" {
            classify(stdout)
        } else {
            reason
        };
        Self {
            operation,
            reason,
            exit_code,
            code: None,
        }
    }

    /// Produces the established renderer availability and diagnostics shape.
    pub fn availability(&self) -> Value {
        let message = match self.reason {
            "cli-missing" => "Docker executable was not found in this environment.",
            "compose-missing" => "The Docker Compose plugin is unavailable.",
            "engine-unreachable" => "The Docker engine is unreachable in the selected context.",
            "permission-denied" => "Access to Docker was denied.",
            _ => "Docker availability could not be established.",
        };
        json!({"available":false,"reason":self.reason,"message":message,"diagnostics":self.diagnostics()})
    }

    /// Preserves the stage and exit status without retaining Docker's output or arguments.
    pub fn diagnostics(&self) -> Value {
        let mut data = json!({"operation":self.operation});
        if let Some(exit_code) = self.exit_code {
            data["exitCode"] = json!(exit_code);
        }
        if let Some(code) = self.code {
            data["code"] = json!(code);
        }
        data
    }

    /// Returns a concise message for explicit lifecycle operations.
    pub fn action(&self, tool: &str, action: &str) -> io::Error {
        let status = self
            .exit_code
            .map_or_else(String::new, |code| format!(" (exit code {code})"));
        invalid(&format!("{tool} {action} failed{status}."))
    }
}

/// Recognizes the same install, permission and connection failures as the desktop.
fn classify(message: &str) -> &'static str {
    let text = message.to_ascii_lowercase();
    if text.contains("failed to spawn process: program not found")
        || text.contains("executable file not found")
    {
        "cli-missing"
    } else if text.contains("permission denied") || text.contains("access is denied") {
        "permission-denied"
    } else if [
        "cannot connect to the docker daemon",
        "is the docker daemon running",
        "error during connect",
        "failed to connect to docker",
        "failed to connect to the docker",
        "connection refused",
    ]
    .iter()
    .any(|message| text.contains(message))
    {
        "engine-unreachable"
    } else if (text.contains("is not a docker command") || text.contains("unknown command"))
        && text.contains("compose")
    {
        "compose-missing"
    } else {
        "unknown"
    }
}
