use std::io;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_git_worktrees::{self, Checkout};
use crate::native_runtime::Connected;
use crate::native_workspace_files::{exchange_with_source, prepare_source_files};
use crate::source_files;
use crate::source_paths::SourcePaths;

const RECEIPT: &str = "opencodexui-creation";

/// Keeps Git and directory checks in the filesystem of the initialized source.
pub(super) struct CreationGit<'a, 'b>(pub Option<&'a Connected<'b>>);

impl CreationGit<'_, '_> {
    /// Gets the filesystem conventions of the source running Git.
    pub fn paths(&self) -> SourcePaths {
        self.0.map_or(SourcePaths::Host, |client| client.paths)
    }

    /// Runs Git in the selected checkout.
    pub fn git(&self, path: &str, args: &[&str]) -> io::Result<String> {
        match self.0 {
            None => native_git_worktrees::git(path, args),
            Some(client) => crate::native_tools::remote_git(client, path, args),
        }
    }

    /// Reads the repository's complete inventory using its own path syntax.
    pub fn inventory(&self, path: &str) -> io::Result<Vec<Checkout>> {
        let output = self.git(path, &["worktree", "list", "--porcelain", "-z"])?;
        native_git_worktrees::parse_inventory(&output, self.paths())
    }

    /// Reads the repository identity from a literal checkout and its common Git directory.
    pub fn repository(&self, path: &str) -> io::Result<String> {
        let Some(client) = self.0 else {
            return native_git_worktrees::repository(path);
        };
        source_files::literal_directory(client, path)?;
        let common = self.git(
            path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let common = client
            .paths
            .normalize(common.trim_end_matches(['\r', '\n']))?;
        source_files::literal_directory(client, &common)?;
        Ok(common)
    }

    /// Compares literal paths according to the source platform.
    pub fn same(&self, left: &str, right: &str) -> bool {
        self.paths().same(left, right).unwrap_or(false)
    }

    /// Ensures a Windows mutation can reach the source helper before journaling dispatch.
    pub fn prepare_mutation(&self, checkout: &str) -> io::Result<()> {
        if let Some(client) = self.0.filter(|client| client.paths.is_windows(checkout)) {
            prepare_source_files(client.file_helpers(), client)
                .map_err(|error| io::Error::other(error.details))?;
        }
        Ok(())
    }

    /// Creates a remote checkout and records success on the source before replying over the pipe.
    pub fn create(
        &self,
        database: &Connection,
        checkout: &str,
        destination: &str,
        common: &str,
        id: &str,
        args: &[&str],
    ) -> io::Result<()> {
        let Some(client) = self.0 else {
            return self.git(checkout, args).map(drop);
        };
        let result = if client.paths.is_windows(checkout) {
            windows_mutation(
                client,
                database,
                json!({
                    "type":"gitWorktree","operation":"create","checkout":checkout,"common":common,
                    "destination":destination,"attempt":id,"args":args
                }),
            )?
        } else {
            create_posix(client, checkout, destination, common, id, args)?
        };
        if result["exitCode"] != 0 {
            let message = result["stderr"].as_str().unwrap_or_default().trim();
            return Err(io::Error::other(format!(
                "Remote Git did not confirm worktree creation. {message}"
            )));
        }
        Ok(())
    }

    /// Requires a receipt for this attempt in Git's linked worktree administration directory.
    pub fn verify_receipt(&self, destination: &str, common: &str, id: &str) -> io::Result<()> {
        let client = self.0.ok_or_else(|| invalid("Expected a remote source."))?;
        let admin = self.git(destination, &["rev-parse", "--absolute-git-dir"])?;
        let paths = client.paths;
        let admin = paths.normalize(admin.trim_end_matches(['\r', '\n']))?;
        let worktrees = paths.join(common, "worktrees");
        if !paths
            .parent(&admin)?
            .is_some_and(|parent| self.same(&parent, &worktrees))
        {
            return Err(invalid(
                "Git did not identify a linked worktree for this creation.",
            ));
        }
        source_files::literal_directory(client, &admin)?;
        let path = paths.join(&admin, RECEIPT);
        source_files::require_literal_metadata(&source_files::metadata(client, &path)?, "isFile")?;
        let result = client.call("opencodex/fs/readFile", json!({"path":path}))?;
        let expected = STANDARD.encode(format!("{id}\n"));
        if result["dataBase64"] != expected {
            return Err(invalid(
                "The Git checkout does not have the receipt for this creation.",
            ));
        }
        Ok(())
    }

    /// Prepares the parent when a managed root was chosen and proves the destination is absent.
    pub fn remote_destination(
        &self,
        checkout: &str,
        destination: &str,
        root: Option<&str>,
        project: &str,
    ) -> io::Result<()> {
        let client = self.0.ok_or_else(|| invalid("Expected a remote source."))?;
        client.paths.validate(destination)?;
        let windows = client.paths.is_windows(checkout);
        if client.paths.is_windows(destination) != windows
            || root.is_some_and(|root| client.paths.is_windows(root) != windows)
        {
            return Err(invalid(
                "The destination must use the checkout's source filesystem.",
            ));
        }
        if let Some(root) = root {
            source_files::literal_directory(client, root)?;
            source_files::ensure_remote_directory(client, &client.paths.join(root, project))?;
        }
        if !self.remote_missing(destination)? {
            return Err(invalid("The destination already exists."));
        }
        Ok(())
    }

    /// Requires a literal reachable parent before interpreting absence.
    pub fn remote_missing(&self, destination: &str) -> io::Result<bool> {
        let client = self.0.ok_or_else(|| invalid("Expected a remote source."))?;
        let paths = client.paths;
        let parent = paths
            .parent(destination)?
            .ok_or_else(|| invalid("Expected a destination parent and name."))?;
        for entry in source_files::directory_names(client, &parent)? {
            if paths.same(&paths.join(&parent, &entry), destination)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Submits a Windows Git operation through the verified source helper and checks its acknowledgement.
pub(super) fn windows_mutation(
    client: &Connected<'_>,
    database: &Connection,
    request: Value,
) -> io::Result<Value> {
    let result = exchange_with_source(client.file_helpers(), client, request, Vec::new(), || {
        client
            .verify_current(database)
            .map_err(opencodex_files::Failure::from)
    })
    .and_then(|result| result)
    .map_err(|error| io::Error::other(error.details))?;
    if result["exitCode"].as_i64().is_none() {
        return Err(invalid(
            "The source helper did not confirm the Git operation's exit status.",
        ));
    }
    Ok(result)
}

/// Creates the checkout and receipt together through the established POSIX launcher.
fn create_posix(
    client: &Connected<'_>,
    checkout: &str,
    destination: &str,
    common: &str,
    id: &str,
    args: &[&str],
) -> io::Result<Value> {
    let script = r#"
set -eu
destination=$1 common=$2 attempt=$3
shift 3
[ ! -e "$destination" ] && [ ! -L "$destination" ] || exit 1
git "$@"
admin=$(git -C "$destination" rev-parse --absolute-git-dir)
case "$admin" in "$common"/worktrees/*) ;; *) exit 1 ;; esac
name=${admin#"$common"/worktrees/}
case "$name" in ''|.|..|*/*) exit 1 ;; esac
[ ! -L "$common/worktrees" ] && [ ! -L "$admin" ] || exit 1
umask 077
set -C
printf '%s\n' "$attempt" > "$admin/opencodexui-creation"
"#;
    let mut argv = vec![
        "sh",
        "-c",
        script,
        "opencodex-worktree",
        destination,
        common,
        id,
    ];
    argv.extend_from_slice(args);
    client.process(checkout, &argv, 28_000)
}
