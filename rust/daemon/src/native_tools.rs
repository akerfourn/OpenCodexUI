use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::params;
use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_profile::string;
use crate::native_runtime::{Connected, Context, required};
use crate::source_paths::SourcePaths;
use crate::{cache_profile, child_process, source_files};

struct Git<'a> {
    path: &'a str,
    remote: Option<Connected<'a>>,
}

struct GitOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

/// Reads Git status for a checkout in its owning filesystem and process environment.
pub(crate) fn git_status(context: &Context, request: &Value) -> io::Result<Value> {
    let git = Git::for_request(context, request)?;
    let inside = match git.run(&["rev-parse", "--is-inside-work-tree"]) {
        Ok(output) => output.success && output.stdout.trim() == "true",
        Err(error) if git.remote.is_some() => return Err(error),
        Err(_) => false,
    };
    let mut status = parse_git_status("");
    if !inside {
        status["isRepository"] = json!(false);
        return Ok(status);
    }
    let output = git.run(&["status", "--porcelain=v2", "-z", "--branch"])?;
    if !output.success {
        return Err(io::Error::other(output.stderr.trim().to_owned()));
    }
    status = parse_git_status(&output.stdout);
    if status["stagedFiles"]
        .as_array()
        .is_some_and(|files| !files.is_empty())
    {
        status["pendingCommitMessage"] = json!(git.pending_message());
    }
    if let Ok(output) = git.run(&["remote", "-v"])
        && output.success
    {
        status["remotes"] = remotes(&output.stdout);
    }
    Ok(status)
}

/// Lists local tags requested when a Git worktree opens.
pub(crate) fn git_tags(context: &Context, request: &Value) -> io::Result<Value> {
    let git = Git::for_request(context, request)?;
    let output = git.run(&[
        "for-each-ref",
        "--sort=-creatordate",
        "--format=%(refname)%09%(refname:short)%09%(objectname)%09%(creatordate:iso-strict)",
        "refs/tags",
    ])?;
    if !output.success {
        return Err(io::Error::other(output.stderr.trim().to_owned()));
    }
    let tags: Vec<_> = output
        .stdout
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let full_name = fields.next()?;
            let name = fields.next().filter(|name| !name.is_empty())?;
            Some(json!({"name":name,"fullName":full_name,
            "targetHash":fields.next().filter(|value| !value.is_empty()),
            "createdAt":fields.next().filter(|value| !value.is_empty()),
            "remoteTargetHash":null,"syncStatus":"unknown"}))
        })
        .collect();
    let names = git.run(&["remote"])?.stdout;
    let preferred = git
        .run(&["config", "--get", "remote.pushDefault"])
        .ok()
        .map(|output| output.stdout);
    let remote = preferred
        .as_deref()
        .map(str::trim)
        .filter(|name| names.lines().any(|line| line == *name))
        .or_else(|| names.lines().find(|name| *name == "origin"))
        .or_else(|| names.lines().next());
    Ok(json!({"tags":tags,"remoteName":remote,
        "remoteError":remote.map(|_| "Remote tag synchronization uses the compatibility backend.")}))
}

/// Verifies source ownership and the exact persisted path whenever a workspace is explicit.
pub(crate) fn checkout<'a>(context: &Context, request: &'a Value) -> io::Result<(&'a str, Source)> {
    let path = required(request, "projectPath")?;
    let source = Source::select(
        &context.cache,
        Some(required(request, "sourceId")?),
        &context.settings,
    )?;
    SourcePaths::for_kind(&source.kind)?.validate(path)?;
    let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
    let owned: bool = database
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM project_workspaces
        WHERE source_id = ?1 AND path = ?2 AND removed_at IS NULL AND (?3 IS NULL OR id = ?3))
        OR (?3 IS NULL AND EXISTS (SELECT 1 FROM projects WHERE source_id = ?1 AND path = ?2))",
            params![source.id, path, string(&request["workspaceId"])],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if !owned {
        return Err(invalid("The checkout does not belong to this source."));
    }
    Ok((path, source))
}

impl<'a> Git<'a> {
    /// Connects only for remote checkouts and preserves local Git inspection while offline.
    fn for_request(context: &'a Context, request: &'a Value) -> io::Result<Self> {
        let (path, source) = checkout(context, request)?;
        let remote = source
            .is_remote()
            .then(|| context.connect(Some(&source.id), false, false, false))
            .transpose()?;
        if remote.is_some() {
            let db = cache_profile::read(&context.cache).map_err(io::Error::other)?;
            source.verify_current(&db)?;
        }
        Ok(Self { path, remote })
    }

    /// Runs a read-only inspection without optional index writes or command interpolation.
    fn run(&self, args: &[&str]) -> io::Result<GitOutput> {
        if let Some(client) = &self.remote {
            return run_remote_git(client, self.path, args);
        }
        let mut command = git_command();
        command
            .current_dir(self.path)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["-c", "core.fsmonitor=false"])
            .args(args);
        child_process::hide_window(&mut command);
        let output = command.output()?;
        Ok(GitOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// Reads complete Git output for source-owned discovery and rejects unsuccessful probes.
pub(crate) fn remote_git(client: &Connected<'_>, path: &str, args: &[&str]) -> io::Result<String> {
    let output = run_remote_git(client, path, args)?;
    if !output.success {
        return Err(io::Error::other(output.stderr.trim().to_owned()));
    }
    Ok(output.stdout)
}

/// Applies the same read-only Git options in the remote environment.
fn run_remote_git(client: &Connected<'_>, path: &str, args: &[&str]) -> io::Result<GitOutput> {
    let mut argv = vec![
        "env",
        "GIT_OPTIONAL_LOCKS=0",
        "git",
        "-c",
        "core.fsmonitor=false",
    ];
    argv.extend(args);
    let result = client.process(path, &argv, 15_000)?;
    if result["stdoutCapReached"] != false || result["stderrCapReached"] != false {
        return Err(invalid(
            "Git inspection output is incomplete on the Codex source.",
        ));
    }
    let code = result["exitCode"]
        .as_i64()
        .ok_or_else(|| invalid("Git inspection has no exit code."))?;
    Ok(GitOutput {
        success: code == 0,
        stdout: result["stdout"].as_str().unwrap_or_default().into(),
        stderr: result["stderr"].as_str().unwrap_or_default().into(),
    })
}

/// Resolves the local Git executable for both source diagnostics and workspace operations.
pub(crate) fn git_command() -> Command {
    #[cfg(windows)]
    {
        let locations = std::env::var_os("PATH")
            .into_iter()
            .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
            .chain(std::env::var_os("ProgramFiles").map(|root| Path::new(&root).join("Git/cmd")))
            .chain(
                std::env::var_os("LOCALAPPDATA")
                    .map(|root| Path::new(&root).join("Programs/Git/cmd")),
            );
        if let Some(executable) = locations
            .filter(|path| path.is_absolute())
            .map(|path| path.join("git.exe"))
            .find(|path| path.is_file())
        {
            return Command::new(executable);
        }
    }
    Command::new("git")
}

/// Parses the NUL-delimited Git format without losing spaces or misreading rename pairs.
fn parse_git_status(output: &str) -> Value {
    let mut records = output.split_terminator('\0');
    let (mut branch, mut upstream, mut ahead, mut behind) = (None, None, 0, 0);
    let (mut staged, mut changed) = (Vec::new(), Vec::new());
    while let Some(record) = records.next() {
        if let Some(value) = record.strip_prefix("# branch.head ") {
            branch = Some(value).filter(|value| !value.is_empty() && *value != "(detached)");
        } else if let Some(value) = record.strip_prefix("# branch.upstream ") {
            upstream = Some(value).filter(|value| !value.is_empty());
        } else if let Some(value) = record.strip_prefix("# branch.ab ") {
            let mut numbers = value.split_whitespace();
            ahead = numbers
                .next()
                .and_then(|value| value.trim_start_matches('+').parse().ok())
                .unwrap_or_default();
            behind = numbers
                .next()
                .and_then(|value| value.trim_start_matches('-').parse().ok())
                .unwrap_or_default();
        } else if let Some(value) = record.strip_prefix("? ") {
            changed.push(file(value, None, None, Some("untracked")));
        } else if let Some(status) = record.as_bytes().first() {
            let position = match status {
                b'1' => 8,
                b'2' => 9,
                b'u' => 10,
                _ => continue,
            };
            let original = (*status == b'2').then(|| records.next()).flatten();
            let mut fields = record.splitn(position + 1, ' ');
            let mut codes = fields.nth(1).unwrap_or_default().bytes();
            let Some(name) = fields.nth(position - 2) else {
                continue;
            };
            let mut index = codes.next().and_then(file_state);
            let mut worktree = codes.next().and_then(file_state);
            if *status == b'2' {
                index = index.or(Some("renamed"));
            }
            if *status == b'u' {
                index = Some("conflicted");
                worktree = index;
            }
            let entry = file(name, original, index, worktree);
            if index.is_some() {
                staged.push(entry.clone());
            }
            if worktree.is_some() {
                changed.push(entry);
            }
        }
    }
    json!({"isRepository": true, "branchName": branch, "upstreamName": upstream,
        "aheadCount": ahead, "behindCount": behind, "changedFiles": changed, "stagedFiles": staged,
        "remotes": [], "pendingCommitMessage": null})
}

/// Maps per-file index and worktree changes to the existing Git status DTO.
fn file(path: &str, original: Option<&str>, index: Option<&str>, worktree: Option<&str>) -> Value {
    json!({"path": path, "originalPath": original, "status": index.or(worktree).unwrap_or("unknown"),
        "stagedStatus": index, "unstagedStatus": worktree})
}

/// Normalizes one porcelain-v2 status byte.
fn file_state(code: u8) -> Option<&'static str> {
    Some(match code {
        b'.' | b' ' => return None,
        b'A' => "added",
        b'M' | b'T' => "modified",
        b'D' => "deleted",
        b'R' => "renamed",
        b'C' => "copied",
        b'U' => "conflicted",
        _ => "unknown",
    })
}

impl Git<'_> {
    /// Reads only the message file corresponding to a verified Git operation marker.
    fn pending_message(&self) -> Option<String> {
        for (marker, message) in [
            ("REVERT_HEAD", "MERGE_MSG"),
            ("MERGE_HEAD", "MERGE_MSG"),
            ("CHERRY_PICK_HEAD", "MERGE_MSG"),
            ("rebase-merge", "COMMIT_EDITMSG"),
            ("rebase-apply", "COMMIT_EDITMSG"),
        ] {
            if self
                .git_path(marker)
                .is_some_and(|marker| self.marker_exists(&marker))
            {
                let message = self.read_message(&self.git_path(message)?)?;
                return Some(message.trim().to_owned()).filter(|message| !message.is_empty());
            }
        }
        None
    }

    /// Resolves Git metadata in the right path space, including secondary checkout markers.
    fn git_path(&self, field: &str) -> Option<String> {
        let output = self
            .run(&["rev-parse", "--path-format=absolute", "--git-path", field])
            .ok()?;
        let resolved = output.stdout.trim_end_matches(['\r', '\n']);
        let paths = self
            .remote
            .as_ref()
            .map_or(SourcePaths::Host, |source| source.paths);
        (output.success && paths.validate(resolved).is_ok()).then(|| resolved.into())
    }

    /// Checks the marker through Git's source rather than through the host filesystem.
    fn marker_exists(&self, path: &str) -> bool {
        match &self.remote {
            Some(source) => source_files::metadata(source, path)
                .is_ok_and(|entry| entry["isDirectory"] == true || entry["isFile"] == true),
            None => Path::new(path).exists(),
        }
    }

    /// Opens the commit message in the same source that reported the marker.
    fn read_message(&self, path: &str) -> Option<String> {
        let Some(source) = &self.remote else {
            return fs::read_to_string(path).ok();
        };
        let metadata = source_files::metadata(source, path).ok()?;
        source_files::require_literal_metadata(&metadata, "isFile").ok()?;
        let reply = source
            .call("opencodex/fs/readFile", json!({"path":path}))
            .ok()?;
        let bytes = STANDARD.decode(reply["dataBase64"].as_str()?).ok()?;
        String::from_utf8(bytes).ok()
    }
}

/// Groups configured fetch and push entries without contacting their remote hosts.
fn remotes(output: &str) -> Value {
    let mut remotes = BTreeMap::new();
    for line in output.lines() {
        let Some((name, target)) = line.split_once('\t') else {
            continue;
        };
        let Some((url, direction)) = target.rsplit_once(' ') else {
            continue;
        };
        let remote = remotes
            .entry(name)
            .or_insert_with(|| json!({"name": name, "fetchUrl": null, "pushUrl": null}));
        match direction {
            "(fetch)" => remote["fetchUrl"] = json!(url),
            "(push)" => remote["pushUrl"] = json!(url),
            _ => {}
        }
    }
    json!(remotes.into_values().collect::<Vec<_>>())
}

/// Accepts only direct Compose YAML files, including optional named variants.
pub(crate) fn compose_name(name: &str) -> bool {
    if name.contains(['\n', '\r', '\0', '/', '\\']) {
        return false;
    }
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    if !matches!(extension, "yml" | "yaml") {
        return false;
    }
    ["compose", "docker-compose"].iter().any(|base| {
        stem.strip_prefix(base)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('.') && suffix.len() > 1)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_git_status_should_keep_the_two_sides_and_original_rename_path() {
        let output = concat!(
            "# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -1\0",
            "1 .M N... 100644 100644 100644 abc abc file with spaces\0",
            "2 R. N... 100644 100644 100644 abc abc R100 renamed file\0old file\0"
        );
        let status = parse_git_status(output);
        assert_eq!(status["aheadCount"], 2);
        assert_eq!(status["behindCount"], 1);
        assert_eq!(status["changedFiles"][0]["path"], "file with spaces");
        assert_eq!(status["stagedFiles"][0]["originalPath"], "old file");
        assert_eq!(status["stagedFiles"][0]["path"], "renamed file");
    }
}
