use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_runtime::{Connected, Context};
use crate::native_tool_context::checkout;
use crate::source_paths::SourcePaths;
use crate::{cache_profile, child_process, source_files};

const GIT_OUTPUT_CAP: usize = 2_000_000;
const GIT_TIMEOUT_MS: u64 = 28_000;
const GIT_EXTENDED_TIMEOUT_MS: u64 = 120_000;

/// Runs Git in the checkout's source or uses the host Git for available local reads.
pub(crate) struct Git<'a> {
    pub path: String,
    client: Option<Connected<'a>>,
}

/// A bounded Git result whose callers may distinguish absent data from incomplete output.
pub(crate) struct GitOutput {
    pub success: bool,
    pub stdout: String,
    stderr: String,
    code: i64,
    pub stdout_capped: bool,
    stderr_capped: bool,
}

/// Reads Git status for a checkout in its owning filesystem and process environment.
pub(crate) fn git_status(context: &Context, request: &Value) -> io::Result<Value> {
    let git = Git::for_request(context, request)?;
    git.status()
}

impl<'a> Git<'a> {
    /// Connects only for remote checkouts and preserves local Git inspection while offline.
    fn for_request(context: &'a Context, request: &Value) -> io::Result<Self> {
        let (path, source) = checkout(context, request)?;
        Self::for_checkout(context, path, &source)
    }

    /// Selects the Git process for an already verified checkout.
    pub fn for_checkout(context: &'a Context, path: String, source: &Source) -> io::Result<Self> {
        let client = source
            .is_remote()
            .then(|| context.connect(Some(&source.id), false, false, false))
            .transpose()?;
        if client.is_some() {
            let db = cache_profile::read(&context.cache).map_err(io::Error::other)?;
            source.verify_current(&db)?;
        }
        Ok(Self { path, client })
    }

    /// Pins Git operations to the owning source's environment and process supervision.
    pub fn from_source(path: String, client: Connected<'a>) -> Self {
        Self {
            path,
            client: Some(client),
        }
    }

    /// Reports file path conventions without inspecting the renderer's host platform.
    pub fn paths(&self) -> SourcePaths {
        self.client
            .as_ref()
            .map_or(SourcePaths::Host, |source| source.paths)
    }

    /// Runs a command and requires complete output, allowing callers to handle Git's exit status.
    pub fn run(&self, args: &[&str]) -> io::Result<GitOutput> {
        self.capture(args, GIT_OUTPUT_CAP)?.require_complete()
    }

    /// Requires successful Git completion and returns both output streams.
    pub fn checked(&self, args: &[&str]) -> io::Result<GitOutput> {
        self.run(args)?.require_success()
    }

    /// Uses the exit status to acknowledge a mutation even when Git clips its output.
    pub fn change(&self, args: &[&str]) -> io::Result<GitOutput> {
        self.capture(args, GIT_OUTPUT_CAP)?.require_success()
    }

    /// Gives merges and remote exchanges the source-owned two-minute Git timeout.
    pub fn extended(&self, args: &[&str]) -> io::Result<GitOutput> {
        run_source_git(
            self.source()?,
            &self.path,
            args,
            GIT_OUTPUT_CAP,
            None,
            GIT_EXTENDED_TIMEOUT_MS,
            None,
        )
    }

    /// Clones a reviewed repository in its source with terminal credential prompts disabled.
    pub fn clone_into(&self, repository: &str, destination: &str) -> io::Result<()> {
        let environment = json!({"GIT_TERMINAL_PROMPT":"0","GCM_INTERACTIVE":"never"});
        run_source_git(
            self.source()?,
            &self.path,
            &[
                "-c",
                "credential.interactive=false",
                "clone",
                "--",
                repository,
                destination,
            ],
            GIT_OUTPUT_CAP,
            None,
            300_000,
            Some(&environment),
        )?
        .require_success()
        .map(drop)
    }

    /// Exposes the pinned source for Git metadata whose filesystem may be remote.
    pub(crate) fn source(&self) -> io::Result<&Connected<'a>> {
        self.client
            .as_ref()
            .ok_or_else(|| invalid("This Git operation requires an initialized source."))
    }

    /// Runs Git without command interpolation or optional index writes.
    pub fn capture(&self, args: &[&str], cap: usize) -> io::Result<GitOutput> {
        self.capture_with_input(args, cap, None)
    }

    /// Feeds path records through stdin while preserving the source process exit code.
    pub fn capture_with_input(
        &self,
        args: &[&str],
        cap: usize,
        input: Option<&[u8]>,
    ) -> io::Result<GitOutput> {
        if let Some(client) = &self.client {
            return run_source_git(client, &self.path, args, cap, input, GIT_TIMEOUT_MS, None);
        }
        let mut command = git_command();
        command
            .current_dir(&self.path)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["-c", "core.fsmonitor=false"])
            .args(args);
        child_process::hide_window(&mut command);
        let output = match input {
            Some(input) => capture_local_input(command, input)?,
            None => command.output()?,
        };
        Ok(GitOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout[..output.stdout.len().min(cap)])
                .into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr[..output.stderr.len().min(cap)])
                .into_owned(),
            code: output.status.code().map_or(-1, i64::from),
            stdout_capped: output.stdout.len() > cap,
            stderr_capped: output.stderr.len() > cap,
        })
    }

    /// Reads the current status DTO, including pending operation messages and local remotes.
    pub fn status(&self) -> io::Result<Value> {
        let inside = match self.run(&["rev-parse", "--is-inside-work-tree"]) {
            Ok(output) => output.success && output.stdout.trim() == "true",
            Err(error) if self.client.is_some() => return Err(error),
            Err(_) => false,
        };
        let mut status = parse_git_status("");
        if !inside {
            status["isRepository"] = json!(false);
            return Ok(status);
        }
        let output = self.checked(&["status", "--porcelain=v2", "-z", "--branch"])?;
        status = parse_git_status(&output.stdout);
        if status["stagedFiles"]
            .as_array()
            .is_some_and(|files| !files.is_empty())
        {
            status["pendingCommitMessage"] = json!(self.pending_message());
        }
        if let Ok(remotes) = self.remotes() {
            status["remotes"] = remotes;
        }
        crate::native_git_exchange::describe(self, &mut status)?;
        Ok(status)
    }

    /// Lists configured fetch and push endpoints from the checkout's Git configuration.
    pub fn remotes(&self) -> io::Result<Value> {
        self.checked(&["remote", "-v"])
            .map(|output| remotes(&output.stdout))
    }
}

/// Reads complete Git output for source-owned discovery and rejects unsuccessful probes.
pub(crate) fn remote_git(client: &Connected<'_>, path: &str, args: &[&str]) -> io::Result<String> {
    Ok(run_source_git(
        client,
        path,
        args,
        GIT_OUTPUT_CAP,
        None,
        GIT_TIMEOUT_MS,
        None,
    )?
    .require_complete()?
    .require_success()?
    .stdout)
}

/// Uses the source supervisor regardless of the path conventions on the desktop.
fn run_source_git(
    client: &Connected<'_>,
    path: &str,
    args: &[&str],
    cap: usize,
    input: Option<&[u8]>,
    timeout_ms: u64,
    environment: Option<&Value>,
) -> io::Result<GitOutput> {
    let host_git;
    let mut argv = match client.paths {
        SourcePaths::Host => {
            host_git = git_command();
            let program = host_git
                .get_program()
                .to_str()
                .ok_or_else(|| invalid("Git executable path is not UTF-8."))?;
            vec![program, "--no-optional-locks", "-c", "core.fsmonitor=false"]
        }
        SourcePaths::Custom if client.paths.is_windows(path) => {
            vec!["git", "--no-optional-locks", "-c", "core.fsmonitor=false"]
        }
        SourcePaths::Posix | SourcePaths::Custom => vec![
            "env",
            "GIT_OPTIONAL_LOCKS=0",
            "git",
            "-c",
            "core.fsmonitor=false",
        ],
    };
    argv.extend(args);
    let result = client.capture_process(path, &argv, timeout_ms, cap, input, environment)?;
    let code = result["exitCode"]
        .as_i64()
        .ok_or_else(|| invalid("Git inspection has no exit code."))?;
    Ok(GitOutput {
        success: code == 0,
        stdout: required_output(&result, "stdout")?.into(),
        stderr: required_output(&result, "stderr")?.into(),
        code,
        stdout_capped: result["stdoutCapReached"] != false,
        stderr_capped: result["stderrCapReached"] != false,
    })
}

/// Refuses a malformed process frame instead of treating absent output as an empty result.
fn required_output<'a>(result: &'a Value, stream: &str) -> io::Result<&'a str> {
    result[stream]
        .as_str()
        .ok_or_else(|| invalid("Git process output is unavailable."))
}

/// Drains both output pipes while submitting input so Git's pipe buffers cannot deadlock.
fn capture_local_input(mut command: Command, input: &[u8]) -> io::Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("Git stdin is piped");
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        let output = child.wait_with_output();
        let sent = writer
            .join()
            .map_err(|_| io::Error::other("Git input writer failed."))?;
        let output = output?;
        if output.status.success() {
            sent?;
        }
        Ok(output)
    })
}

impl GitOutput {
    /// Checks the complete exit status when more than zero is a normal result.
    pub fn exit_code(&self) -> i64 {
        self.code
    }

    /// Rejects truncated output before it can be inspected as a complete snapshot.
    pub fn require_complete(self) -> io::Result<Self> {
        if self.stdout_capped || self.stderr_capped {
            return Err(invalid("Git process output is incomplete."));
        }
        Ok(self)
    }

    /// Returns Git's message on failure, including when a process prints only to stdout.
    pub fn require_success(self) -> io::Result<Self> {
        if self.success {
            return Ok(self);
        }
        let details = [self.stderr.trim(), self.stdout.trim()]
            .into_iter()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if details.is_empty() {
            return Err(io::Error::other(format!(
                "Git exited with code {}.",
                self.code
            )));
        }
        Err(io::Error::other(details))
    }

    /// Preserves the output of a successful commit for the existing renderer result.
    pub fn combined(&self) -> String {
        [self.stdout.as_str(), self.stderr.as_str()]
            .into_iter()
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }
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
        (output.success && self.paths().validate(resolved).is_ok()).then(|| resolved.into())
    }

    /// Checks the marker through Git's source rather than through the host filesystem.
    fn marker_exists(&self, path: &str) -> bool {
        match &self.client {
            Some(source) if source.paths != SourcePaths::Host => {
                source_files::metadata(source, path)
                    .is_ok_and(|entry| entry["isDirectory"] == true || entry["isFile"] == true)
            }
            _ => Path::new(path).exists(),
        }
    }

    /// Opens the commit message in the same source that reported the marker.
    fn read_message(&self, path: &str) -> Option<String> {
        let Some(source) = self
            .client
            .as_ref()
            .filter(|source| source.paths != SourcePaths::Host)
        else {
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
