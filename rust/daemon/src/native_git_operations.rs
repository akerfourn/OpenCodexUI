use std::borrow::Cow;
use std::io;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_runtime::{Context, required};
use crate::native_tool_context::checkout;
use crate::native_tools::Git;
use crate::native_worktree_activity::{git_guard, source_guard};
use crate::{cache_profile, project_preferences, source_files};

#[path = "native_git_diff.rs"]
mod diff;
#[path = "native_git_history.rs"]
mod history;
#[path = "native_git_tags.rs"]
mod tags;

/// Identifies Git tools handled by the Rust application runtime.
pub(crate) fn supports(method: &str) -> bool {
    is_mutation(method)
        || crate::native_git_sync::supports(method)
        || matches!(
            method,
            "git.fileDiff.read"
                | "git.log"
                | "git.commit.details"
                | "git.tag.commitsSince"
                | "git.branches"
                | "git.remotes"
                | "git.tags"
        )
}

/// Identifies operations that must exclude other Git mutations in the checkout.
fn is_mutation(method: &str) -> bool {
    matches!(
        method,
        "git.init"
            | "git.stage"
            | "git.unstage"
            | "git.commit"
            | "git.branch.create"
            | "git.checkout"
            | "git.remote.upsert"
            | "git.remote.remove"
            | "git.merge"
            | "git.merge.to"
            | "git.fetch"
            | "git.pull"
            | "git.push"
            | "git.branch.publish"
            | "git.tags.fetch"
            | "git.tags.push"
            | "git.tag.create"
            | "git.tag.push"
    )
}

/// Dispatches Git work on an explicit source and holds the workspace maintenance guard.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    if crate::native_git_sync::supports(method) {
        return Ok(crate::native_git_sync::execute(context, request, method));
    }
    if method == "git.fileDiff.read" {
        required(request, "workspaceId")?;
        required(request, "projectId")?;
    }
    let (path, owner) = checkout(context, request)?;
    let _source_guard = source_guard(context, &owner.id, false)?;
    let _git_guard = is_mutation(method)
        .then(|| git_guard(context, &owner.id, &path))
        .transpose()?;
    if method == "git.tags" && owner.kind == "local" {
        return tags::list_local(context, path, &owner);
    }
    let git = connected_git(context, request, path, &owner)?;
    match method {
        "git.fileDiff.read" => diff::read(&git, request),
        "git.log" => history::log(&git, request),
        "git.commit.details" => history::commit_details(&git, required(request, "hash")?),
        "git.tag.commitsSince" => history::commits_since_tag(&git, required(request, "tagName")?),
        "git.branches" => branches(&git),
        "git.remotes" => git.remotes(),
        "git.tags" | "git.tags.fetch" | "git.tags.push" | "git.tag.create" | "git.tag.push" => {
            tags::execute(&git, request, method)
        }
        "git.commit" => {
            let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
            commit(&git, &database, request, &owner.id)
        }
        _ => update(&git, request, method),
    }
}

/// Opens Git under the existing source guard and rechecks the persisted checkout identity.
pub(crate) fn connected_git<'a>(
    context: &'a Context,
    request: &Value,
    path: String,
    owner: &Source,
) -> io::Result<Git<'a>> {
    let client = context.connect(Some(&owner.id), false, false, false)?;
    source_files::require_directory(&client, &path)?;
    let (current_path, current_owner) = checkout(context, request)?;
    if current_path != path || current_owner.id != owner.id {
        return Err(invalid("The checkout changed before running Git."));
    }
    let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
    client.verify_current(&database)?;
    Ok(Git::from_source(path, client))
}

/// Updates the selected checkout or its Git configuration and returns the panel's status DTO.
fn update(git: &Git<'_>, request: &Value, method: &str) -> io::Result<Value> {
    match method {
        "git.init" => drop(git.change(&["init"])?),
        "git.stage" | "git.unstage" => update_index(git, request, method == "git.stage")?,
        "git.branch.create" | "git.checkout" => {
            switch_branch(git, request, method == "git.branch.create")?
        }
        "git.remote.upsert" => upsert_remote(git, request)?,
        "git.remote.remove" => {
            let remote = text(request, "name")?;
            git.change(&["remote", "remove", "--", remote])?;
        }
        _ => crate::native_git_exchange::update(git, request, method)?,
    }
    git.status().map_err(|error| {
        io::Error::other(format!(
            "Git completed the operation, but status could not be refreshed. {error}"
        ))
    })
}

/// Stages or resets only the literal paths selected in the renderer.
fn update_index(git: &Git<'_>, request: &Value, stage: bool) -> io::Result<()> {
    let selected = request["paths"]
        .as_array()
        .filter(|paths| !paths.is_empty())
        .ok_or_else(|| invalid("At least one path is required."))?;
    let paths = selected
        .iter()
        .map(|value| {
            let path = value
                .as_str()
                .ok_or_else(|| invalid("Expected a Git file path."))?;
            relative_path(git, path, true)
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mut args = vec!["--literal-pathspecs"];
    if stage {
        args.extend(["add", "--"]);
    } else {
        // A path-limited reset updates the index even before the first commit.
        args.extend(["reset", "--quiet", "--"]);
    }
    args.extend(paths.iter().map(Cow::as_ref));
    git.change(&args).map(drop)
}

/// Preserves literal paths and Git's trailing slash on directory entries for index operations.
fn relative_path<'a>(
    git: &Git<'_>,
    path: &'a str,
    allow_directory: bool,
) -> io::Result<Cow<'a, str>> {
    let windows = git.paths().is_windows(&git.path);
    let path = if windows && path.contains('\\') {
        Cow::Owned(path.replace('\\', "/"))
    } else {
        Cow::Borrowed(path)
    };
    let components = if allow_directory {
        path.strip_suffix('/').unwrap_or(&path)
    } else {
        path.as_ref()
    };
    if path.contains('\0')
        || (windows && path.contains(':'))
        || components.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(invalid(
            "Git requires a normalized repository-relative file path.",
        ));
    }
    Ok(path)
}

/// Reads the owning project's saved commit policy immediately before invoking Git.
fn commit(
    git: &Git<'_>,
    database: &Connection,
    request: &Value,
    source_id: &str,
) -> io::Result<Value> {
    let message = text(request, "message")?;
    let project = required(request, "projectId")?;
    let protected = protected_branches(database, project, source_id)?;
    if !protected.is_empty() {
        let current = git.checked(&["branch", "--show-current"])?;
        let branch = current.stdout.trim_end_matches(['\r', '\n']);
        if protected.iter().any(|name| name == branch) {
            return Err(invalid(&format!(
                "Commits are blocked on the protected branch \"{branch}\"."
            )));
        }
    }
    let output = git.change(&["commit", "-m", message])?;
    Ok(json!({"ok":true,"output":output.combined()}))
}

/// Returns the exact project's commit protection for commits and reviewed integration.
pub(crate) fn protected_branches(
    database: &Connection,
    project: &str,
    source_id: &str,
) -> io::Result<Vec<String>> {
    let preferences: Option<String> = database
        .query_row(
            "SELECT preferences_json FROM projects WHERE id=? AND source_id=? AND kind='project'",
            params![project, source_id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    let preferences = project_preferences::parse(preferences.as_deref());
    Ok(preferences["git"]["commitProtectedBranches"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect())
}

/// Reads local and remote refs and marks the branch selected in this exact checkout.
fn branches(git: &Git<'_>) -> io::Result<Value> {
    let output = git.checked(&[
        "for-each-ref",
        "--sort=refname",
        "--format=%(refname)%09%(upstream:short)%09%(HEAD)",
        "refs/heads",
        "refs/remotes",
    ])?;
    let branches = output
        .stdout
        .lines()
        .map(branch)
        .collect::<io::Result<Vec<_>>>()?;
    Ok(Value::Array(branches.into_iter().flatten().collect()))
}

/// Maps one ref row, excluding the remote's symbolic default branch.
fn branch(line: &str) -> io::Result<Option<Value>> {
    let fields = line.split('\t').collect::<Vec<_>>();
    let [full, upstream, current] = fields.as_slice() else {
        return Err(invalid("Git returned an incomplete branch row."));
    };
    let (kind, name) = if let Some(name) = full.strip_prefix("refs/heads/") {
        ("local", name)
    } else if let Some(name) = full.strip_prefix("refs/remotes/") {
        if name.ends_with("/HEAD") {
            return Ok(None);
        }
        ("remote", name)
    } else {
        return Err(invalid("Git returned a ref outside the branch namespace."));
    };
    Ok(Some(json!({"name":name,"fullName":full,"kind":kind,
        "upstreamName":(!upstream.is_empty()).then_some(upstream),"isCurrent":kind=="local" && *current=="*"})))
}

/// Switches to a reviewed branch or creates a new local branch without path checkout semantics.
fn switch_branch(git: &Git<'_>, request: &Value, create: bool) -> io::Result<()> {
    let name = text(request, "branchName")?;
    if name.starts_with('-') || name == "HEAD" {
        return Err(invalid("Invalid branch name."));
    }
    if create {
        validate_ref(git, &format!("refs/heads/{name}"))?;
        return git.change(&["switch", "-c", name]).map(drop);
    }
    match required(request, "branchKind")? {
        "local" => {
            let reference = format!("refs/heads/{name}");
            validate_ref(git, &reference)?;
            git.checked(&["show-ref", "--verify", "--quiet", &reference])?;
            git.change(&["switch", "--no-guess", "--", name]).map(drop)
        }
        "remote" => {
            let reference = format!("refs/remotes/{name}");
            validate_ref(git, &reference)?;
            git.checked(&["show-ref", "--verify", "--quiet", &reference])?;
            git.change(&["switch", "--track", "--", &reference])
                .map(drop)
        }
        _ => Err(invalid("Expected a local or remote Git branch.")),
    }
}

/// Applies the requested add or edit only when the remote's reviewed existence still matches.
fn upsert_remote(git: &Git<'_>, request: &Value) -> io::Result<()> {
    let name = text(request, "name")?;
    let url = text(request, "url")?;
    let names = git.checked(&["remote"])?;
    let exists = names.stdout.lines().any(|remote| remote == name);
    match (&request["mode"], exists) {
        (Value::Null, _) => {}
        (mode, true) if mode == "add" => {
            return Err(invalid(&format!("Git remote \"{name}\" already exists.")));
        }
        (mode, false) if mode == "update" => {
            return Err(invalid(&format!("Git remote \"{name}\" no longer exists.")));
        }
        (mode, _) if mode == "add" || mode == "update" => {}
        _ => {
            return Err(invalid(
                "Expected an add or update mode for the Git remote.",
            ));
        }
    }
    let action = if exists { "set-url" } else { "add" };
    git.change(&["remote", action, "--", name, url]).map(drop)
}

/// Validates a ref after the caller selected its Git namespace.
fn validate_ref(git: &Git<'_>, reference: &str) -> io::Result<()> {
    git.checked(&["check-ref-format", reference]).map(drop)
}

/// Trims a user-visible text field without changing internal whitespace.
fn text<'a>(request: &'a Value, field: &str) -> io::Result<&'a str> {
    let value = required(request, field)?.trim();
    if value.is_empty() || value.contains('\0') {
        return Err(invalid(&format!("Expected a non-empty Git {field}.")));
    }
    Ok(value)
}
