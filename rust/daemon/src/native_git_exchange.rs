use std::collections::BTreeMap;
use std::io;

use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_runtime::required;
use crate::native_tools::Git;

/// Resolves the preferred named remote for tag exchanges and first publication.
pub(crate) fn default_remote(git: &Git<'_>) -> io::Result<Option<String>> {
    let names = git.checked(&["remote"])?;
    let remotes = names.stdout.lines().collect::<Vec<_>>();
    if remotes.is_empty() {
        return Ok(None);
    }
    let preferred = git.run(&["config", "--get", "remote.pushDefault"])?;
    match preferred.exit_code() {
        0 | 1 => (),
        _ => return Err(invalid("Cannot read the preferred Git remote.")),
    }
    let preferred = preferred.stdout.trim();
    if preferred.is_empty() {
        let remote = remotes.iter().copied().find(|&name| name == "origin");
        return Ok(Some(remote.unwrap_or(remotes[0]).into()));
    }
    if !remotes.contains(&preferred) {
        return Err(invalid("The preferred Git remote no longer exists."));
    }
    Ok(Some(preferred.into()))
}

/// Resolves a named destination before an operation that needs a remote.
pub(crate) fn require_remote(git: &Git<'_>) -> io::Result<String> {
    default_remote(git)?.ok_or_else(|| invalid("No Git remote is configured for this repository."))
}

/// Reports the source-local synchronization destination and counts for that exact branch.
pub(crate) fn describe(git: &Git<'_>, status: &mut Value) -> io::Result<()> {
    let output = git.run(&[
        "config",
        "--null",
        "--get-regexp",
        r"^(remote\.pushdefault|branch\..*\.(pushremote|remote|merge))$",
    ])?;
    let output = if output.exit_code() == 1 {
        output
    } else {
        output.require_success()?
    };
    let config: BTreeMap<_, _> = output
        .stdout
        .split('\0')
        .filter_map(|record| record.split_once('\n'))
        .collect();
    let branch = status["branchName"].as_str();
    let upstream = branch.and_then(|name| setting(&config, name, "remote"));
    let preferred = config.get("remote.pushdefault").copied();
    let remotes = status["remotes"].as_array().unwrap();
    let favorite = preferred.or_else(|| {
        remotes
            .iter()
            .find(|remote| remote["name"] == "origin")
            .or_else(|| remotes.first())
            .and_then(|remote| remote["name"].as_str())
    });
    let branch_remote = branch
        .and_then(|name| setting(&config, name, "pushremote"))
        .or_else(|| upstream.filter(|name| preferred.is_none() && Some(*name) != favorite));
    let remote = branch_remote
        .or(favorite)
        .filter(|name| remotes.iter().any(|remote| remote["name"] == *name));
    let destination = branch.zip(remote).map(|(branch, remote)| {
        let target = setting(&config, branch, "merge")
            .filter(|_| upstream == Some(remote))
            .and_then(|reference| reference.strip_prefix("refs/heads/"))
            .unwrap_or(branch);
        (remote, target)
    });
    let counts = counts(git, status, destination)?;
    status["synchronization"] = json!({
        "favoriteRemote":favorite,
        "branchRemote":branch_remote,
        "target":destination.map(|(remote, branch)| json!({"remoteName":remote,"branchName":branch})),
    });
    if let Some((ahead, behind)) = counts {
        status["aheadCount"] = json!(ahead);
        status["behindCount"] = json!(behind);
    }
    Ok(())
}

/// Looks up the branch subsection without altering its case or interpreting it as a regex.
fn setting<'a>(config: &BTreeMap<&str, &'a str>, branch: &str, name: &str) -> Option<&'a str> {
    config
        .get(format!("branch.{branch}.{name}").as_str())
        .copied()
}

/// Reuses Git's reported upstream counts or compares against the selected tracking ref.
fn counts(
    git: &Git<'_>,
    status: &Value,
    destination: Option<(&str, &str)>,
) -> io::Result<Option<(u64, u64)>> {
    let Some((remote, branch)) = destination else {
        return Ok(None);
    };
    if status["upstreamName"] == format!("{remote}/{branch}") {
        return Ok(None);
    }
    let comparison = format!("HEAD...refs/remotes/{remote}/{branch}");
    let output = git.run(&["rev-list", "--left-right", "--count", &comparison, "--"])?;
    if output.success {
        let mut fields = output.stdout.split_whitespace();
        let ahead = fields.next().and_then(|count| count.parse().ok());
        let behind = fields.next().and_then(|count| count.parse().ok());
        if let (Some(ahead), Some(behind), None) = (ahead, behind, fields.next()) {
            return Ok(Some((ahead, behind)));
        }
    }
    let output = git.run(&["rev-list", "--count", "HEAD", "--"])?;
    let ahead = if output.success {
        output.stdout.trim().parse().unwrap_or(0)
    } else {
        0
    };
    Ok(Some((ahead, 0)))
}

/// Applies the requested branch exchange without implicitly resolving conflicts.
pub(crate) fn update(git: &Git<'_>, request: &Value, method: &str) -> io::Result<()> {
    match method {
        "git.merge" => merge(git, &local_branch(git, required(request, "branchName")?)?),
        "git.merge.to" => merge_to(git, request),
        "git.fetch" => fetch(git),
        "git.pull" => git
            .extended(&["pull", "--ff-only"])?
            .require_success()
            .map(drop),
        "git.push" => git.extended(&["push"])?.require_success().map(drop),
        "git.branch.publish" => publish(git),
        _ => Err(invalid("Unsupported Git exchange.")),
    }
}

/// Merges only the reviewed full local branch and lets Git retain conflict state.
fn merge(git: &Git<'_>, reference: &str) -> io::Result<()> {
    git.extended(&["merge", "--no-edit", "--", reference])?
        .require_success()
        .map(drop)
}

/// Preserves dirty files and keeps the selected target checked out after a merge conflict.
fn merge_to(git: &Git<'_>, request: &Value) -> io::Result<()> {
    let target = required(request, "targetBranchName")?.trim();
    let status = git.status()?;
    if status["isRepository"] != true {
        return Err(invalid("This project is not a Git repository."));
    }
    let source = status["branchName"]
        .as_str()
        .ok_or_else(|| invalid("Cannot merge from a detached HEAD."))?;
    if source == target {
        return Err(invalid(
            "The target branch must differ from the current branch.",
        ));
    }
    if request["allowDirtyWorktree"] != true
        && ["stagedFiles", "changedFiles"].iter().any(|field| {
            status[*field]
                .as_array()
                .is_some_and(|files| !files.is_empty())
        })
    {
        return Err(invalid(
            "Cannot merge to another branch with uncommitted changes.",
        ));
    }
    let source = local_branch(git, source)?;
    local_branch(git, target).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidInput {
            invalid("The target branch must be a local branch.")
        } else {
            error
        }
    })?;
    git.extended(&["switch", "--no-guess", "--", target])?
        .require_success()?;
    merge(git, &source)
}

/// Validates a literal local branch separately from Git's revision expressions.
fn local_branch(git: &Git<'_>, name: &str) -> io::Result<String> {
    let name = name.trim();
    if name.is_empty() || name.starts_with('-') || name == "HEAD" || name.contains('\0') {
        return Err(invalid("Invalid local Git branch name."));
    }
    let reference = format!("refs/heads/{name}");
    if !git.run(&["check-ref-format", &reference])?.success
        || !git
            .run(&["show-ref", "--verify", "--quiet", &reference])?
            .success
    {
        return Err(invalid("The selected local Git branch no longer exists."));
    }
    Ok(reference)
}

/// Fetches the selected named remote while leaving the checkout and index intact.
fn fetch(git: &Git<'_>) -> io::Result<()> {
    let status = git.status()?;
    if status["isRepository"] != true {
        return Err(invalid("This project is not a Git repository."));
    }
    let sync = &status["synchronization"];
    let remote = sync["branchRemote"]
        .as_str()
        .or_else(|| sync["favoriteRemote"].as_str())
        .filter(|name| {
            status["remotes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|remote| remote["name"] == *name)
        })
        .ok_or_else(|| {
            invalid("Choose an existing Git synchronization remote before checking for updates.")
        })?;
    git.extended(&["fetch", "--", remote])?
        .require_success()
        .map(drop)
}

/// Sets upstream for a first publication and preserves Git's configured push for an existing upstream.
fn publish(git: &Git<'_>) -> io::Result<()> {
    let status = git.status()?;
    if status["isRepository"] != true {
        return Err(invalid("This project is not a Git repository."));
    }
    let branch = status["branchName"]
        .as_str()
        .ok_or_else(|| invalid("Cannot publish a detached HEAD."))?;
    if status["upstreamName"].is_string() {
        return git.extended(&["push"])?.require_success().map(drop);
    }
    let remote = require_remote(git)?;
    let reference = local_branch(git, branch)?;
    git.extended(&["push", "--set-upstream", "--", &remote, &reference])?
        .require_success()
        .map(drop)
}
