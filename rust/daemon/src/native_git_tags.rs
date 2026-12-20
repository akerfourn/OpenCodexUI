use std::collections::BTreeMap;
use std::io;

use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_git_exchange::{default_remote, require_remote};
use crate::native_runtime::{Context, required};
use crate::native_tools::{Git, GitOutput};

/// Keeps local tag metadata available while an explicit source is offline.
pub(crate) fn list_local(context: &Context, path: String, source: &Source) -> io::Result<Value> {
    let git = Git::for_checkout(context, path, source)?;
    list(&git, |remote| {
        let client = context.connect(Some(&source.id), false, false, false)?;
        let database = crate::cache_profile::read(&context.cache).map_err(io::Error::other)?;
        client.verify_current(&database)?;
        query(&Git::from_source(git.path.clone(), client), remote)
    })
}

/// Runs the existing tag operations inside the verified checkout and mutation guard.
pub(crate) fn execute(git: &Git<'_>, request: &Value, method: &str) -> io::Result<Value> {
    let mut warning = None;
    match method {
        "git.tags" => (),
        "git.tags.fetch" => warning = fetch(git),
        "git.tags.push" => {
            let remote = require_remote(git)?;
            git.extended(&["push", "--tags", "--", &remote])?
                .require_success()?;
        }
        "git.tag.create" => {
            let name = tag_name(git, request)?;
            git.change(&["tag", "--", name])?;
        }
        "git.tag.push" => {
            let name = tag_name(git, request)?;
            let remote = require_remote(git)?;
            let reference = format!("refs/tags/{name}");
            let mut args = vec!["push"];
            if request["force"] == true {
                args.push("--force");
            }
            args.extend(["--", &remote, &reference]);
            git.extended(&args)?.require_success()?;
        }
        _ => return Err(invalid("Unsupported Git tag operation.")),
    }
    let mut result = list(git, |remote| query(git, remote))?;
    if method == "git.tags.fetch" {
        result["warning"] = json!(warning);
    }
    Ok(result)
}

/// Lists local tags in Git's order and annotates them with a best-effort remote snapshot.
fn list(
    git: &Git<'_>,
    remote_query: impl FnOnce(&str) -> io::Result<GitOutput>,
) -> io::Result<Value> {
    let local = git.checked(&[
        "for-each-ref",
        "--sort=-creatordate",
        "--format=%(refname)%09%(objectname)%09%(creatordate:iso-strict)",
        "refs/tags",
    ])?;
    let (remote, error, snapshot) = match default_remote(git) {
        Ok(Some(remote)) => match remote_query(&remote) {
            Ok(output) => (Some(remote), None, output.stdout),
            Err(error) => (Some(remote), Some(error.to_string()), String::new()),
        },
        Ok(None) => (None, None, String::new()),
        Err(error) => (None, Some(error.to_string()), String::new()),
    };
    let remote_tags: BTreeMap<_, _> = snapshot
        .lines()
        .filter_map(|line| {
            let (hash, reference) = line.split_once('\t')?;
            let name = reference.strip_prefix("refs/tags/")?;
            (!hash.is_empty()).then_some((name, hash))
        })
        .collect();
    let known_remote = remote.is_some() && error.is_none();
    let tags = local
        .stdout
        .lines()
        .filter_map(|line| tag(line, &remote_tags, known_remote))
        .collect::<Vec<_>>();
    Ok(json!({"tags":tags,"remoteName":remote,"remoteError":error}))
}

/// Uses the tag namespace to disambiguate tags with names shared by branches.
fn tag(line: &str, remote_tags: &BTreeMap<&str, &str>, known_remote: bool) -> Option<Value> {
    let mut fields = line.split('\t');
    let reference = fields.next()?;
    let name = reference.strip_prefix("refs/tags/")?;
    let target = fields.next().filter(|value| !value.is_empty());
    let created = fields.next().filter(|value| !value.is_empty());
    let remote = remote_tags.get(name).copied();
    let sync = match (known_remote, target, remote) {
        (false, _, _) => "unknown",
        (true, Some(local), Some(remote)) if local == remote => "synced",
        (true, Some(_), Some(_)) => "diverged",
        (true, _, _) => "local-only",
    };
    Some(json!({
        "name":name,"fullName":reference,"targetHash":target,"createdAt":created,
        "remoteTargetHash":remote,"syncStatus":sync
    }))
}

/// Reads tag objects without fetching, peeling annotated refs, or modifying tracking state.
fn query(git: &Git<'_>, remote: &str) -> io::Result<GitOutput> {
    git.extended(&["ls-remote", "--tags", "--refs", "--", remote])?
        .require_complete()?
        .require_success()
}

/// Validates the requested tag as exactly one Git ref before any mutation.
fn tag_name<'a>(git: &Git<'_>, request: &'a Value) -> io::Result<&'a str> {
    let name = required(request, "tagName")?.trim();
    if name.is_empty() || name.contains('\0') {
        return Err(invalid("Tag name is required."));
    }
    if name.starts_with('-') {
        return Err(invalid("Tag name cannot start with a dash."));
    }
    git.checked(&["check-ref-format", &format!("refs/tags/{name}")])?;
    Ok(name)
}

/// Preserves the tag fetch fallback and warning when Git rejects the initial command.
fn fetch(git: &Git<'_>) -> Option<String> {
    let first = match git.extended(&["fetch", "--tags", "--prune-tags"]) {
        Ok(output) => output.require_success().err()?,
        Err(error) => return Some(error.to_string()),
    };
    let fallback = git
        .extended(&["fetch", "--tags"])
        .and_then(GitOutput::require_success);
    Some(match fallback {
        Ok(_) => first.to_string(),
        Err(error) => format!("{first}\n{error}"),
    })
}
