use std::io;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_command_runs::{CommandRun, CommandTarget};
use crate::native_profile::write_connection;
use crate::native_runtime::{Connected, Context, required};
use crate::native_workspace::snapshot;
use crate::native_worktree_activity::source_guard;
use crate::native_worktrees::find_primary;
use crate::project_commands::{self, Command};
use crate::source_paths::SourcePaths;
use crate::{native_tool_context, source_files};

/// Runs a saved command in a checkout owned by its project and source.
pub(crate) fn run(context: &Context, request: &Value) -> io::Result<Value> {
    let db = write_connection(&context.cache)?;
    let id = required(request, "commandId")?;
    let command = project_commands::read(&db, id).map_err(io::Error::other)?;
    let mut scope = json!({
        "projectId":command.project_id, "projectPath":request["projectPath"],
        "sourceId":request["sourceId"], "workspaceId":request["workspaceId"]
    });
    if scope["sourceId"].is_null() && scope["workspaceId"].is_null() {
        scope["sourceId"] = json!(
            db.query_row(
                "SELECT source_id FROM projects WHERE id=?1",
                [&command.project_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .map_err(io::Error::other)?
        );
    }
    let (path, source) = native_tool_context::checkout(context, &scope)?;
    let guard = source_guard(context, &source.id, false)?;
    let client = context.connect(Some(&source.id), false, false, false)?;
    let environment = host_environment(client.paths);
    let argv = shell(&client, &path, &command.command, environment.as_ref())?;
    let (current_path, current_source) = native_tool_context::checkout(context, &scope)?;
    if current_path != path || current_source.id != source.id {
        return Err(invalid("The command's checkout changed."));
    }
    source.verify_current(&db)?;
    let target = CommandTarget {
        source: source.id,
        path,
        workspace: scope["workspaceId"].as_str().map(str::to_owned),
        preparation: false,
    };
    let run = CommandRun::create(context, &db, command, target, guard)?;
    client.start_command(run, argv, environment)
}

/// Starts only the saved preparation command whose exact contents were reviewed.
pub(crate) fn prepare(context: &Context, input: &Value) -> io::Result<Value> {
    let project = required(input, "projectId")?;
    let source = required(input, "sourceId")?;
    let workspace = required(input, "workspaceId")?;
    let path = required(input, "workspacePath")?;
    let db = write_connection(&context.cache)?;
    let guard = source_guard(context, source, false)?;
    let (_, root) = find_primary(&db, project, source)?;
    let client = context.connect(Some(source), false, false, false)?;
    source_files::literal_directory(&client, path)?;
    source_files::literal_directory(&client, &root)?;
    let config = client.call("opencodex/config/read", json!({"workingDirectory":root}))?;
    if !client.paths.trusted(&config["config"]["projects"], &root) {
        return Err(invalid(
            "Trust the project in Codex before running its preparation command.",
        ));
    }
    let target = CommandTarget {
        source: source.into(),
        path: path.into(),
        workspace: Some(workspace.into()),
        preparation: true,
    };
    let reviewed = &input["command"];
    let command = reviewed_command(&db, project, workspace, &target, reviewed)?;
    let environment = host_environment(client.paths);
    let argv = shell(&client, path, &command.command, environment.as_ref())?;
    // Shell discovery can take time. Revalidate path, project and command before launching.
    if find_primary(&db, project, source)?.1 != root {
        return Err(invalid("The workspace preparation project changed."));
    }
    reviewed_command(&db, project, workspace, &target, reviewed)?;
    let run = CommandRun::create(context, &db, command, target, guard)?;
    client.start_command(run, argv, environment)
}

/// Verifies catalogue ownership and rejects edits made after the confirmation dialog opened.
fn reviewed_command(
    db: &Connection,
    project: &str,
    workspace: &str,
    target: &CommandTarget,
    reviewed: &Value,
) -> io::Result<Command> {
    let entry = snapshot(db, workspace)?;
    if entry["projectId"] != project
        || entry["sourceId"] != target.source
        || entry["path"] != target.path
        || !entry["removedAt"].is_null()
        || entry["removalPending"] == true
        || entry["movePending"] == true
    {
        return Err(invalid(
            "Workspace preparation context changed. Reopen its confirmation dialog.",
        ));
    }
    let id = required(reviewed, "id")?;
    let configured: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?1 AND source_id=?2
         AND json_extract(preferences_json,'$.workspacePreparation.commandId')=?3)",
            params![project, target.source, id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if !configured {
        return Err(invalid("The configured preparation command changed."));
    }
    let command = project_commands::read(db, id).map_err(io::Error::other)?;
    let current = json!(&command);
    let reviewed_fields = [
        "id",
        "name",
        "command",
        "executionMode",
        "persistLogs",
        "updatedAt",
    ];
    if command.project_id != project
        || reviewed_fields
            .iter()
            .any(|key| current.get(key) != reviewed.get(key))
    {
        return Err(invalid(
            "The preparation command changed. Review its current contents before running it.",
        ));
    }
    Ok(command)
}

/// Forwards the legacy allowlist of host paths to host-local command shells.
fn host_environment(paths: SourcePaths) -> Option<Value> {
    if paths != SourcePaths::Host {
        return None;
    }
    let keys = [
        "PATH",
        "HOME",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "APPDATA",
        "LOCALAPPDATA",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "CODEX_HOME",
        "OPENCODEX_CODEX_COMMAND",
    ];
    let values = keys.into_iter().filter_map(|key| {
        let value = std::env::var(key).ok().filter(|value| !value.is_empty())?;
        Some((key.to_owned(), Value::String(value)))
    });
    Some(Value::Object(values.collect()))
}

/// Uses the source's supported shell and forwards its script once.
fn shell(
    client: &Connected<'_>,
    path: &str,
    script: &str,
    environment: Option<&Value>,
) -> io::Result<Vec<String>> {
    let script = script.trim();
    if script.is_empty() || script.contains('\0') {
        return Err(invalid("Command must contain a valid script."));
    }
    if client.paths.is_windows(path) {
        return powershell(client, path, script, environment);
    }
    Ok(["sh", "-lc", script].map(str::to_owned).to_vec())
}

/// Selects PowerShell on the execution source and preserves script encoding and exit status.
pub(crate) fn powershell(
    client: &Connected<'_>,
    path: &str,
    script: &str,
    environment: Option<&Value>,
) -> io::Result<Vec<String>> {
    let program = powershell_executable(client, path, environment)?;
    let script = format!(
        "{script}\nif (-not $?) {{\n  if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {{ exit $LASTEXITCODE }}\n  exit 1\n}}\nexit 0"
    );
    Ok(powershell_args(program, &script))
}

/// Resolves PowerShell through the owning source's PATH.
pub(crate) fn powershell_executable(
    client: &Connected<'_>,
    path: &str,
    environment: Option<&Value>,
) -> io::Result<&'static str> {
    let mut options = json!({
        "argv":["where.exe","/q","$PATH:pwsh.exe"], "workingDirectory":path, "timeoutMs":5_000
    });
    if let Some(environment) = environment {
        options["env"] = environment.clone();
    }
    let probe = client.call("opencodex/command/exec", options)?;
    match probe["exitCode"].as_i64() {
        Some(0) => Ok("pwsh.exe"),
        Some(1) => Ok("powershell.exe"),
        _ => Err(invalid("Unable to detect PowerShell on this source.")),
    }
}

/// Passes a complete PowerShell script without shell-dependent argument parsing.
pub(crate) fn powershell_args(program: &str, script: &str) -> Vec<String> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let encoded = STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    [
        program,
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-OutputFormat",
        "Text",
        "-EncodedCommand",
        &encoded,
    ]
    .map(str::to_owned)
    .to_vec()
}
