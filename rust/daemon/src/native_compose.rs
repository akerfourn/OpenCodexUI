use std::{fs, io};

use rusqlite::params;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::application_wire::invalid;
use crate::native_profile::{string, write_connection};
use crate::native_runtime::{Connected, Context, required};
use crate::native_tool_context::checkout;
use crate::native_tools::compose_name;
use crate::native_worktree_activity::{busy, source_guard};
use crate::source_files;
use crate::source_paths::{SourcePaths, join_posix};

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
    let (selected, issue) = match string(&request["composeFile"]) {
        Some(file) if discovered.iter().any(|entry| entry == file) => (Some(file), None),
        Some(_) => (None, Some("missing")),
        None if discovered.len() == 1 => (discovered.first().map(String::as_str), None),
        None if discovered.len() > 1 => (None, Some("required")),
        None => (None, None),
    };
    let mut snapshot = json!({"projectPath":path,"sourceId":source,"composeFile":selected,
        "composeFiles":discovered,"selectionIssue":issue,"errorMessage":null,"services":[]});
    if let Some(selected) = selected {
        match services(context, request, path, selected, remote.as_ref()) {
            Ok(services) => snapshot["services"] = services,
            Err(error) => snapshot["errorMessage"] = json!(error.to_string()),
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
) -> io::Result<Value> {
    let source = required(request, "sourceId")?;
    let _guard = source_guard(context, source, false)?;
    let local;
    let client = match remote {
        Some(remote) => remote,
        None => {
            local = context.connect(Some(source), false, false, false)?;
            &local
        }
    };
    source_files::literal_directory(client, path)?;
    let namespace = match string(&request["workspaceId"]) {
        Some(id) => {
            let db = write_connection(&context.cache)?;
            let workspace = crate::native_workspace::snapshot(&db, id)?;
            if workspace["sourceId"] != source
                || workspace["path"] != path
                || !workspace["removedAt"].is_null()
                || workspace["movePending"] == true
            {
                return Err(invalid(
                    "The workspace moved or is unavailable for Compose inspection.",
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
    let mut prefix = vec!["compose", "--project-directory", path, "--file", file];
    if let Some(namespace) = &namespace {
        prefix.extend(["--project-name", namespace]);
    }
    let mut args = prefix.clone();
    args.extend(["config", "--services"]);
    let names = docker(client, path, &args)?;
    prefix.extend(["ps", "--all", "--no-trunc", "--format", "json"]);
    let output = docker(client, path, &prefix)?;
    let rows = records(&output)?;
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
        .collect::<io::Result<Vec<_>>>()?;
    Ok(Value::Array(values))
}

/// Accepts both newline-delimited objects and the older Compose array format.
fn records(output: &str) -> io::Result<Vec<Value>> {
    if output.trim_start().starts_with('[') {
        return serde_json::from_str(output).map_err(io::Error::other);
    }
    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(io::Error::other))
        .collect()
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
            SourcePaths::Posix => remote_files(client, path)?,
        }
        .is_empty()
    {
        return Ok(());
    }
    let namespace = workspace.map(|(project, id, _)| project_name(project, id));
    let output = docker(
        client,
        path,
        &["container", "ls", "--all", "--no-trunc", "--format", "json"],
    )?;
    let paths = [Some(path), previous]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    for container in records(&output)? {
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
        let metadata = source_files::metadata(client, &join_posix(path, name))?;
        if source_files::require_literal_metadata(&metadata, "isFile").is_ok() {
            files.push(name.to_owned());
        }
    }
    files.sort();
    Ok(files)
}

/// Accepts only complete Docker command output from the workspace's actual source.
fn docker(client: &Connected<'_>, path: &str, args: &[&str]) -> io::Result<String> {
    let argv: Vec<_> = std::iter::once("docker")
        .chain(args.iter().copied())
        .collect();
    let result = client.process(path, &argv, 15_000)?;
    if result["exitCode"] != 0 {
        return Err(invalid(
            "Docker could not complete its workspace inventory.",
        ));
    }
    if result["stdoutCapReached"] != false {
        return Err(invalid("Docker workspace inventory is incomplete."));
    }
    result["stdout"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| invalid("Docker workspace inventory is unavailable."))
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
