use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::native_git_operations::protected_branches;
use crate::native_runtime::Context;
use crate::native_tools::{Git, GitOutput};
use crate::source_paths::SourcePaths;
use crate::{cache_profile, native_directory, native_git_worktrees, source_files};

use super::{Failure, Inspection, Operation, OperationKind, Result, Target};

const MAX_METADATA: usize = 65_536;

/// Binds Git and worktree metadata to the same explicit source generation.
pub(super) struct Repository<'a> {
    pub git: Git<'a>,
    pub directory: String,
    context: &'a Context,
    project: &'a str,
}

impl<'a> Repository<'a> {
    /// Reads the worktree-specific Git directory once for serialization and recovery.
    pub fn open(git: Git<'a>, context: &'a Context, project: &'a str) -> Result<Self> {
        let output = git.run(&["rev-parse", "--absolute-git-dir"])?;
        if !output.success {
            return Err(command_failure("notRepository", output));
        }
        let directory = output.stdout.trim_end_matches(['\r', '\n']).to_owned();
        git.paths().validate(&directory)?;
        Ok(Self {
            git,
            directory,
            context,
            project,
        })
    }

    /// Runs supervised Git with bounded, complete output and a remote exchange timeout.
    pub fn run(&self, args: &[&str]) -> Result<GitOutput> {
        self.git
            .extended(args)?
            .require_complete()
            .map_err(|error| Failure::with_details("gitFailed", error.to_string()))
    }

    /// Treats nonzero process completion as a structured Git failure.
    pub fn checked(&self, args: &[&str]) -> Result<GitOutput> {
        Ok(self.run(args)?.require_success()?)
    }

    /// Returns the trimmed scalar written by a successful Git command.
    pub fn text(&self, args: &[&str]) -> Result<String> {
        Ok(self.checked(args)?.stdout.trim().into())
    }

    /// Reads optional settings while distinguishing Git's missing key from actual errors.
    pub fn config(&self, key: &str, boolean: bool) -> Result<Option<String>> {
        let mut args = vec!["config"];
        if boolean {
            args.push("--type=bool");
        }
        args.extend(["--get", key]);
        let output = self.run(&args)?;
        if output.exit_code() == 1 {
            return Ok(None);
        }
        Ok(Some(output.require_success()?.stdout.trim().into()))
    }

    /// Distinguishes an unborn branch from a usable commit without parsing localized errors.
    pub fn head(&self) -> Result<String> {
        let output = self.run(&["rev-parse", "--verify", "HEAD"])?;
        if !output.success {
            return Err(Failure::new("noCommits"));
        }
        Ok(commit_id(output.stdout.trim())?.into())
    }

    /// Reapplies the project's saved branch preferences before creating or rewriting commits.
    pub fn require_unprotected(&self, branch: &str) -> Result<()> {
        let database = cache_profile::read(&self.context.cache).map_err(io::Error::other)?;
        let source = self.git.source()?;
        source.verify_current(&database)?;
        let protected = protected_branches(&database, self.project, &source.source_id)?;
        if protected.iter().any(|name| name == branch) {
            return Err(Failure::new("protectedBranch"));
        }
        Ok(())
    }

    /// Discovers the current operation from Git metadata without contacting a remote.
    pub fn inspect(&self) -> Result<Inspection> {
        let status = self.git.status()?;
        if status["isRepository"] != true {
            return Err(Failure::new("notRepository"));
        }
        let entries = self.names(&self.directory)?;
        let operation = self.operation(&entries, &status)?;
        let suggested_target = self.suggest(&status, operation.as_ref())?;
        Ok(Inspection {
            status,
            operation,
            suggested_target,
        })
    }

    /// Rechecks the branch, commit and working files at each synchronization boundary.
    pub fn require_ready(
        &self,
        branch: Option<&str>,
        head: Option<&str>,
        allow_dirty: bool,
    ) -> Result<Inspection> {
        let inspection = self.inspect()?;
        if inspection.operation.is_some() {
            return Err(Failure::new("operationInProgress"));
        }
        let current = inspection.status["branchName"]
            .as_str()
            .ok_or_else(|| Failure::new("detachedHead"))?;
        if branch.is_some_and(|expected| expected != current) {
            return Err(Failure::new("reviewChanged"));
        }
        if let Some(expected) = head
            && self.head()? != expected
        {
            return Err(Failure::new("reviewChanged"));
        }
        if !allow_dirty {
            let tracked =
                files(&inspection.status, "changedFiles").any(|file| file["status"] != "untracked");
            let staged = files(&inspection.status, "stagedFiles").next().is_some();
            if tracked || staged {
                return Err(Failure::new("dirtyWorktree"));
            }
        }
        Ok(inspection)
    }

    /// Validates the selected branch and resolves one push URL without allowing mirror pushes.
    pub fn push_url(&self, target: &Target, status: &Value) -> Result<String> {
        let remote = &target.remote_name;
        let branch = &target.branch_name;
        if !has_remote(status, remote)
            || remote.starts_with('-')
            || branch.starts_with('-')
            || branch != branch.trim()
            || branch == "HEAD"
            || branch.contains('\0')
            || !self
                .run(&["check-ref-format", &format!("refs/heads/{branch}")])?
                .success
        {
            return Err(Failure::new("invalidTarget"));
        }
        let output = self.checked(&["remote", "get-url", "--push", "--all", "--", remote])?;
        let mut urls = output.stdout.lines().filter(|url| !url.is_empty());
        let url = urls
            .next()
            .ok_or_else(|| Failure::new("unsupportedRemote"))?;
        if urls.next().is_some()
            || self
                .config(&format!("remote.{remote}.mirror"), true)?
                .as_deref()
                == Some("true")
        {
            return Err(Failure::new("unsupportedRemote"));
        }
        Ok(url.into())
    }

    /// Reads the exact remote branch tip and treats a missing remote ref as an unpublished branch.
    pub fn remote_head(&self, url: &str, branch: &str) -> Result<Option<String>> {
        let reference = format!("refs/heads/{branch}");
        let output = self.run(&["ls-remote", "--exit-code", "--heads", "--", url, &reference])?;
        if output.exit_code() == 2 {
            return Ok(None);
        }
        let output = output.require_success()?;
        let mut fields = output.stdout.split_whitespace();
        let hash = fields.next().ok_or_else(|| Failure::new("remoteChanged"))?;
        if fields.next() != Some(reference.as_str()) || fields.next().is_some() {
            return Err(Failure::new("remoteChanged"));
        }
        Ok(Some(commit_id(hash)?.into()))
    }

    /// Suggests the configured destination, including the saved branch during a detached rebase.
    fn suggest(&self, status: &Value, operation: Option<&Operation>) -> Result<Option<Target>> {
        if status["branchName"].is_string() {
            let target = &status["synchronization"]["target"];
            return Ok(target["remoteName"]
                .as_str()
                .zip(target["branchName"].as_str())
                .map(|(remote, branch)| Target {
                    remote_name: remote.into(),
                    branch_name: branch.into(),
                    set_upstream: status["upstreamName"].is_null(),
                }));
        }
        let Some(branch) = operation.and_then(|operation| operation.branch_name.as_deref()) else {
            return Ok(None);
        };
        let remotes = status["remotes"].as_array().unwrap();
        let fallback = remotes
            .iter()
            .find(|remote| remote["name"] == "origin")
            .or_else(|| remotes.first())
            .and_then(|remote| remote["name"].as_str());
        let Some(fallback) = fallback else {
            return Ok(None);
        };
        let upstream = self.text(&[
            "for-each-ref",
            "--format=%(upstream:remotename)%00%(upstream:remoteref)",
            &format!("refs/heads/{branch}"),
        ])?;
        let (upstream_remote, upstream_ref) = upstream.split_once('\0').unwrap_or(("", ""));
        let configured = match self.config(&format!("branch.{branch}.pushRemote"), false)? {
            Some(remote) => Some(remote),
            None => self.config("remote.pushDefault", false)?,
        };
        let remote = configured.as_deref().unwrap_or(upstream_remote);
        let remote = if has_remote(status, remote) {
            remote
        } else {
            fallback
        };
        let branch = if remote == upstream_remote {
            upstream_ref.strip_prefix("refs/heads/").unwrap_or(branch)
        } else {
            branch
        };
        Ok(Some(Target {
            remote_name: remote.into(),
            branch_name: branch.into(),
            set_upstream: upstream_remote.is_empty(),
        }))
    }

    /// Captures a restart-safe identity from this source's Git metadata and conflicts.
    fn operation(&self, names: &[String], status: &Value) -> Result<Option<Operation>> {
        let mut branch = status["branchName"].as_str().map(str::to_owned);
        let mut identity = Vec::new();
        let exists = |name| names.iter().any(|file| file == name);
        let kind = if let Some(rebase) = names
            .iter()
            .find(|name| matches!(name.as_str(), "rebase-merge" | "rebase-apply"))
        {
            let path = self.marker_path(rebase)?;
            let files = self.names(&path)?;
            if ["head-name", "orig-head", "onto"]
                .iter()
                .all(|field| files.iter().any(|name| name == *field))
            {
                let head = self.marker(&format!("{rebase}/head-name"))?;
                branch = head.strip_prefix("refs/heads/").map(str::to_owned);
                identity.extend([
                    head,
                    self.marker(&format!("{rebase}/orig-head"))?,
                    self.marker(&format!("{rebase}/onto"))?,
                ]);
                OperationKind::Rebase
            } else {
                OperationKind::Other
            }
        } else if exists("MERGE_HEAD") {
            identity.extend([self.marker("MERGE_HEAD")?, self.head()?]);
            OperationKind::Merge
        } else if ["CHERRY_PICK_HEAD", "REVERT_HEAD", "sequencer", "BISECT_LOG"]
            .into_iter()
            .any(exists)
        {
            OperationKind::Other
        } else {
            return Ok(None);
        };
        let source = &self.git.source()?.source_id;
        let proof = json!([source, self.directory, kind, branch, identity]);
        let fingerprint = format!("{:x}", Sha256::digest(proof.to_string().as_bytes()));
        let mut seen = HashSet::new();
        let conflicts = files(status, "changedFiles")
            .chain(files(status, "stagedFiles"))
            .filter(|file| file["status"] == "conflicted")
            .filter_map(|file| file["path"].as_str())
            .filter(|path| seen.insert(*path))
            .map(str::to_owned)
            .collect();
        Ok(Some(Operation {
            kind,
            branch_name: branch,
            fingerprint,
            conflicts,
        }))
    }

    /// Gets the worktree-specific metadata path without constructing it on the desktop host.
    fn marker_path(&self, name: &str) -> Result<String> {
        let output = self.checked(&["rev-parse", "--path-format=absolute", "--git-path", name])?;
        let path = output.stdout.trim_end_matches(['\r', '\n']).to_owned();
        self.git.paths().validate(&path)?;
        Ok(path)
    }

    /// Reads a bounded literal state marker in the source filesystem.
    fn marker(&self, name: &str) -> Result<String> {
        let path = self.marker_path(name)?;
        let data = match self.git.paths() {
            SourcePaths::Host => read_local_marker(Path::new(&path))?,
            SourcePaths::Posix | SourcePaths::Custom => {
                let source = self.git.source()?;
                let metadata = source_files::metadata(source, &path)?;
                source_files::require_literal_metadata(&metadata, "isFile")?;
                let reply = source.call("opencodex/fs/readFile", json!({"path":path}))?;
                reply["dataBase64"]
                    .as_str()
                    .filter(|data| data.len() <= MAX_METADATA.div_ceil(3) * 4)
                    .and_then(|data| STANDARD.decode(data).ok())
                    .ok_or_else(|| Failure::new("gitFailed"))?
            }
        };
        if data.len() > MAX_METADATA {
            return Err(Failure::with_details(
                "gitFailed",
                "Git operation metadata is too large.",
            ));
        }
        let text = String::from_utf8(data)
            .map_err(|error| Failure::with_details("gitFailed", error.to_string()))?;
        Ok(text.trim().into())
    }

    /// Lists only the Git directory owned by this worktree on the actual source.
    fn names(&self, path: &str) -> Result<Vec<String>> {
        if self.git.paths() == SourcePaths::Host {
            return fs::read_dir(path)?
                .map(|entry| {
                    entry?
                        .file_name()
                        .into_string()
                        .map_err(|_| io::Error::other("Git operation metadata name is not UTF-8."))
                        .map_err(Failure::from)
                })
                .collect();
        }
        let reply = self
            .git
            .source()?
            .call("opencodex/fs/readDirectory", json!({"path":path}))?;
        reply["entries"]
            .as_array()
            .ok_or_else(|| Failure::new("gitFailed"))?
            .iter()
            .map(required_name)
            .collect()
    }
}

/// Refuses absolute or compound names from a remote directory response.
fn required_name(entry: &Value) -> Result<String> {
    entry["fileName"]
        .as_str()
        .filter(|name| !matches!(*name, "" | "." | "..") && !name.contains(['/', '\0']))
        .map(str::to_owned)
        .ok_or_else(|| Failure::new("gitFailed"))
}

/// Keeps local Git metadata reads bounded and excludes link targets.
fn read_local_marker(path: &Path) -> io::Result<Vec<u8>> {
    let metadata = native_directory::metadata(path)?
        .filter(|metadata| metadata.is_file() && !native_git_worktrees::is_link(metadata))
        .ok_or_else(|| io::Error::other("Git operation metadata is no longer available."))?;
    if metadata.len() > MAX_METADATA as u64 {
        return Err(io::Error::other("Git operation metadata is too large."));
    }
    let mut buffer = Vec::new();
    File::open(path)?
        .take(MAX_METADATA as u64 + 1)
        .read_to_end(&mut buffer)?;
    Ok(buffer)
}

/// Returns only fixed SHA-1 or SHA-256 object names for use in Git revision arguments.
pub(super) fn commit_id(value: &str) -> Result<&str> {
    if !matches!(value.len(), 40 | 64)
        || !value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(Failure::new("reviewChanged"));
    }
    Ok(value)
}

/// Checks a configured name instead of accepting arbitrary URLs from the renderer.
pub(super) fn has_remote(status: &Value, remote: &str) -> bool {
    files(status, "remotes").any(|entry| entry["name"] == remote)
}

/// Iterates plain status entries within the existing Git status DTO.
fn files<'a>(status: &'a Value, field: &str) -> impl Iterator<Item = &'a Value> {
    status[field].as_array().into_iter().flatten()
}

/// Converts a process exit into the issue supplied by the call site.
pub(super) fn command_failure(issue: &'static str, output: GitOutput) -> Failure {
    match output.require_success() {
        Ok(_) => Failure::new(issue),
        Err(error) => Failure::with_details(issue, error.to_string()),
    }
}
