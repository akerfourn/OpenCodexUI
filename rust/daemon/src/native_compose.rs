use std::{fs, io};

use rusqlite::params;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::application_wire::invalid;
use crate::native_docker::{self as docker_cli, Failure, INVENTORY};
use crate::native_profile::{string, write_connection};
use crate::native_runtime::{Connected, Context, required};
use crate::native_tool_context::checkout;
use crate::native_tools::compose_name;
use crate::native_worktree_activity::{busy, source_guard};
use crate::source_files;
use crate::source_paths::SourcePaths;

/// Reads the selected workspace stack in its existing namespace without starting containers.
pub(crate) fn snapshot(context: &Context, request: &Value) -> io::Result<Value> {
    let (path, owner) = checkout(context, request)?;
    let path = path.as_str();
    let source = &owner.id;
    let remote = owner
        .is_remote()
        .then(|| context.connect(Some(source), false, false, false))
        .transpose()?;
    if remote.is_some() {
        let db = crate::cache_profile::read(&context.cache).map_err(io::Error::other)?;
        owner.verify_current(&db)?;
    }
    let discovered = match &remote {
        Some(client) => remote_files(client, path)?,
        None => files(path)?,
    };
    let (selected, issue) = selection(&discovered, request);
    let mut snapshot = json!({"projectPath":path,"sourceId":source,"composeFile":selected,
        "composeFiles":discovered,"selectionIssue":issue,"errorMessage":null,"services":[]});
    if let Some(selected) = selected {
        match services(context, request, path, selected, remote.as_ref()) {
            Ok(services) => snapshot["services"] = services,
            Err(error) => {
                let availability = error.availability();
                if availability["reason"] == "unknown" {
                    snapshot["errorMessage"] =
                        json!(error.action("Docker Compose", "snapshot").to_string());
                    snapshot["diagnostics"] = error.diagnostics();
                } else {
                    snapshot["availability"] = availability;
                }
            }
        }
    }
    Ok(snapshot)
}

/// Maps configured service names and their containers through the source's Compose CLI.
fn services(
    context: &Context,
    request: &Value,
    path: &str,
    file: &str,
    remote: Option<&Connected<'_>>,
) -> Result<Value, Failure> {
    let safe = |error| Failure::io("snapshot", error);
    let source = required(request, "sourceId").map_err(safe)?;
    let _guard = source_guard(context, source, false).map_err(safe)?;
    let local;
    let client = match remote {
        Some(remote) => remote,
        None => {
            local = context
                .connect(Some(source), false, false, false)
                .map_err(safe)?;
            &local
        }
    };
    source_files::literal_directory(client, path).map_err(safe)?;
    let namespace = namespace(context, request, path, source).map_err(safe)?;
    let mut prefix = arguments(path, file, namespace.as_deref());
    let mut args = prefix.clone();
    args.extend(["config", "--services"]);
    let names = docker_cli::run_source(client, path, "compose-config", &args, 30_000)
        .and_then(|output| output.complete_stdout("compose-config"))?;
    prefix.extend(["ps", "--all", "--no-trunc", "--format", "json"]);
    let output = docker_cli::run_source(client, path, "compose-ps", &prefix, 30_000)
        .and_then(|output| output.complete_stdout("compose-ps"))?;
    let rows = docker_cli::records(&output, "compose-ps")?;
    let values = names
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| {
            let containers = rows
                .iter()
                .filter(|row| row["Service"] == name)
                .map(container)
                .collect::<io::Result<Vec<_>>>()?;
            Ok(json!({"name":name,"state":service_state(&containers),"containers":containers}))
        })
        .collect::<io::Result<Vec<_>>>()
        .map_err(|_| Failure::unknown("compose-ps"))?;
    Ok(Value::Array(values))
}

/// Controls one explicitly selected service or reads its log in the owned checkout.
pub(crate) fn service(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let service = docker_cli::identifier(request, "serviceName")?;
    let (path, owner) = checkout(context, request)?;
    let _guard = source_guard(context, &owner.id, false)?;
    let client = context.connect(Some(&owner.id), false, false, false)?;
    let db = crate::cache_profile::read(&context.cache).map_err(io::Error::other)?;
    client.verify_current(&db)?;
    if checkout(context, request)?.0 != path {
        return Err(invalid("The workspace moved before the Compose operation."));
    }
    source_files::literal_directory(&client, &path)?;
    let discovered = match client.paths {
        SourcePaths::Host => files(&path)?,
        SourcePaths::Posix | SourcePaths::Custom => remote_files(&client, &path)?,
    };
    let (file, issue) = selection(&discovered, request);
    let file = file.ok_or_else(|| match issue {
        Some("missing") => invalid("The selected Compose file no longer exists."),
        Some("required") => invalid("Select a Compose file for this workspace."),
        _ => invalid("No Docker Compose file was found in the workspace."),
    })?;
    let namespace = namespace(context, request, &path, &owner.id)?;
    let mut args = arguments(&path, file, namespace.as_deref());
    let (operation, action, trailing, timeout) = match method {
        "docker.compose.service.up" => ("compose-up", "up", Some("--detach"), 300_000),
        "docker.compose.service.stop" => ("compose-stop", "stop", None, 120_000),
        "docker.compose.service.restart" => ("compose-restart", "restart", None, 120_000),
        "docker.compose.service.logs.read" => return logs(&client, &path, args, request, service),
        _ => unreachable!("checked Compose route"),
    };
    args.push(action);
    args.extend(trailing);
    args.push(service);
    docker_cli::run_source(&client, &path, operation, &args, timeout)
        .map_err(|error| error.action("Docker Compose", action))?;
    Ok(json!({"ok":true}))
}

/// Reads the log for one selected service without following future output.
fn logs(
    client: &Connected<'_>,
    path: &str,
    args: Vec<&str>,
    request: &Value,
    service: &str,
) -> io::Result<Value> {
    let tail = docker_cli::log_tail(request)?.to_string();
    let args: Vec<_> = args
        .into_iter()
        .chain(["logs", "--no-color", "--tail", &tail, service])
        .collect();
    let output = docker_cli::run_source(client, path, "compose-logs", &args, 30_000)
        .map_err(|error| error.action("Docker Compose", "logs"))?;
    let mut logs = output.logs();
    logs["serviceName"] = json!(service);
    Ok(logs)
}

/// Selects one direct file and keeps stale or ambiguous selections distinguishable in the UI.
fn selection<'a>(files: &'a [String], request: &Value) -> (Option<&'a str>, Option<&'static str>) {
    match request["composeFile"].as_str() {
        Some(value) => match files.iter().find(|file| *file == value) {
            Some(file) => (Some(file), None),
            None => (None, Some("missing")),
        },
        None if files.len() == 1 => (files.first().map(String::as_str), None),
        None if files.len() > 1 => (None, Some("required")),
        None => (None, None),
    }
}

/// Keeps each Compose call scoped to the selected file and stable worktree name.
fn arguments<'a>(path: &'a str, file: &'a str, namespace: Option<&'a str>) -> Vec<&'a str> {
    let mut args = vec!["compose", "--project-directory", path, "--file", file];
    if let Some(namespace) = namespace {
        args.extend(["--project-name", namespace]);
    }
    args
}

/// Persists the Compose activity marker before starting any command that can affect a worktree.
fn namespace(
    context: &Context,
    request: &Value,
    path: &str,
    source: &str,
) -> io::Result<Option<String>> {
    let namespace = match string(&request["workspaceId"]) {
        Some(id) => {
            let db = write_connection(&context.cache)?;
            let workspace = crate::native_workspace::snapshot(&db, id)?;
            if workspace["sourceId"] != source
                || workspace["path"] != path
                || !workspace["removedAt"].is_null()
                || workspace["movePending"] == true
                || workspace["removalPending"] == true
            {
                return Err(invalid(
                    "The workspace moved or is unavailable for Docker Compose.",
                ));
            }
            db.execute(
                "UPDATE project_workspaces SET compose_used=1 WHERE id=? AND path=?",
                params![id, path],
            )
            .map_err(io::Error::other)?;
            (workspace["isPrimary"] != true)
                .then(|| project_name(workspace["projectId"].as_str().unwrap_or_default(), id))
        }
        None => None,
    };
    Ok(namespace)
}

/// Retains display-only network port and lifecycle data.
fn container(row: &Value) -> io::Result<Value> {
    let name = required(row, "Name")?;
    let state = required(row, "State")?;
    let health = row["Health"].as_str().unwrap_or_default();
    let code = row["ExitCode"]
        .as_i64()
        .ok_or_else(|| invalid("Compose omitted the container's exit code."))?;
    let ports = row["Publishers"].as_array().into_iter().flatten().map(|port| {
        Ok(json!({"url":port["URL"].as_str().ok_or_else(|| invalid("Compose returned an invalid publisher."))?,
            "targetPort":port["TargetPort"].as_u64().ok_or_else(|| invalid("Compose returned an invalid target port."))?,
            "publishedPort":port["PublishedPort"].as_u64().ok_or_else(|| invalid("Compose returned an invalid published port."))?,
            "protocol":required(port,"Protocol")?}))
    }).collect::<io::Result<Vec<_>>>()?;
    Ok(json!({"name":name,"state":state,"health":health,"exitCode":code,"publishers":ports}))
}

/// Aggregates missing, stopped, running, unhealthy and mixed instances for the renderer.
fn service_state(containers: &[Value]) -> &'static str {
    let mut running = 0;
    let mut stopped = 0;
    let mut healthy = 0;
    for container in containers {
        match container["state"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "running" => {
                running += 1;
                let health = container["health"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                if health == "unhealthy" {
                    return "unhealthy";
                }
                if matches!(health.as_str(), "" | "healthy") {
                    healthy += 1;
                }
            }
            "created" | "exited" | "dead" | "stopped" => stopped += 1,
            _ => {}
        }
    }
    match containers.len() {
        0 => "missing",
        count if stopped == count => "stopped",
        count if healthy == count => "running",
        _ if running + stopped == 0 => "unknown",
        _ => "partial",
    }
}

/// Protects both stable OpenCodexUI stacks and stacks started in an affected directory.
pub(crate) fn require_idle(
    client: &Connected<'_>,
    path: &str,
    previous: Option<&str>,
    workspace: Option<(&str, &str, bool)>,
) -> io::Result<()> {
    let used = workspace.is_some_and(|(_, _, used)| used);
    if !used
        && match client.paths {
            SourcePaths::Host => files(path)?,
            SourcePaths::Posix | SourcePaths::Custom => remote_files(client, path)?,
        }
        .is_empty()
    {
        return Ok(());
    }
    let namespace = workspace.map(|(project, id, _)| project_name(project, id));
    let output = docker_cli::run_source(client, path, "container-list", INVENTORY, 15_000)
        .and_then(|output| output.complete_stdout("container-list"))
        .map_err(inventory_error)?;
    let paths = [Some(path), previous]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    for container in docker_cli::records(&output, "container-list").map_err(inventory_error)? {
        let state = string(&container["State"])
            .ok_or_else(|| invalid("Docker container state is unavailable."))?;
        let labels = container["Labels"]
            .as_str()
            .ok_or_else(|| invalid("Docker container labels are unavailable."))?;
        if matches!(
            state.to_ascii_lowercase().as_str(),
            "created" | "exited" | "dead"
        ) {
            continue;
        }
        if active_workspace_labels(labels, namespace.as_deref(), &paths, client.paths) {
            return Err(busy(
                "Stop Docker Compose services in this workspace before workspace maintenance.",
            ));
        }
    }
    Ok(())
}

/// Uses the same namespace as the existing Docker Compose UI, including after a rename.
pub(crate) fn project_name(project: &str, workspace: &str) -> String {
    let digest = format!(
        "{:x}",
        Sha256::digest(json!([project, workspace]).to_string())
    );
    format!("opencodex-{}", &digest[..24])
}

/// Lists only regular, direct Compose files the source can actually use.
pub(crate) fn files(path: &str) -> io::Result<Vec<String>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && let Some(name) = entry.file_name().to_str()
            && compose_name(name)
        {
            files.push(name.to_owned());
        }
    }
    files.sort();
    Ok(files)
}

/// Discovers only direct, literal Compose files in the remote project directory.
fn remote_files(client: &Connected<'_>, path: &str) -> io::Result<Vec<String>> {
    let listing = client.call("opencodex/fs/readDirectory", json!({"path":path}))?;
    let entries = listing["entries"]
        .as_array()
        .ok_or_else(|| invalid("Compose files could not be listed on the Codex source."))?;
    let mut files = Vec::new();
    for entry in entries.iter().filter(|entry| entry["isFile"] == true) {
        let Some(name) = string(&entry["fileName"]).filter(|name| compose_name(name)) else {
            continue;
        };
        let metadata = source_files::metadata(client, &client.paths.join(path, name))?;
        if source_files::require_literal_metadata(&metadata, "isFile").is_ok() {
            files.push(name.to_owned());
        }
    }
    files.sort();
    Ok(files)
}

/// Keeps a failed or incomplete inventory from authorizing maintenance.
fn inventory_error(_: Failure) -> io::Error {
    invalid("Docker could not complete its workspace inventory.")
}

/// Recognizes active labels from both current and legacy names and working directories.
fn active_workspace_labels(
    labels: &str,
    namespace: Option<&str>,
    paths: &[&str],
    space: SourcePaths,
) -> bool {
    const WORKING_DIRECTORY: &str = "com.docker.compose.project.working_dir=";
    for label in labels.split(',') {
        if let Some(name) = label.strip_prefix("com.docker.compose.project=")
            && Some(name) == namespace
        {
            return true;
        }
        if let Some(directory) = label.strip_prefix(WORKING_DIRECTORY)
            && paths
                .iter()
                .any(|path| space.contains(path, directory).unwrap_or(true))
        {
            return true;
        }
    }
    // Docker flattens labels to comma-separated strings even when a value contains a comma.
    paths
        .iter()
        .any(|path| path.contains(',') && labels.contains(&format!("{WORKING_DIRECTORY}{path}")))
}
