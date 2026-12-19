use std::io;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::json;

use crate::application_wire::invalid;
use crate::native_git_worktrees::{self, Checkout};
use crate::native_runtime::Connected;
use crate::source_files;
use crate::source_paths::{SourcePaths, join_posix, normalize_posix};

const RECEIPT: &str = "opencodexui-creation";

/// Keeps Git and directory checks in the filesystem of the initialized source.
pub(super) struct CreationGit<'a, 'b>(pub Option<&'a Connected<'b>>);

impl CreationGit<'_, '_> {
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
        native_git_worktrees::parse_inventory(
            &output,
            self.0.map_or(SourcePaths::Host, |client| client.paths),
        )
    }

    /// Reads the repository identity from a literal checkout and its common Git directory.
    pub fn repository(&self, path: &str) -> io::Result<String> {
        let Some(client) = self.0 else {
            return native_git_worktrees::repository(path);
        };
        if client.paths.is_windows(path) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Remote Git worktree maintenance requires a POSIX source.",
            ));
        }
        source_files::literal_directory(client, path)?;
        let common = self.git(
            path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let common = normalize_posix(common.trim_end_matches('\n'))?;
        source_files::literal_directory(client, &common)?;
        Ok(common)
    }

    /// Compares literal paths according to the source platform.
    pub fn same(&self, left: &str, right: &str) -> bool {
        match self.0 {
            None => native_git_worktrees::same_path(left, right),
            Some(_) => left == right,
        }
    }

    /// Creates a remote checkout and records success on the source before replying over the pipe.
    pub fn create(
        &self,
        checkout: &str,
        destination: &str,
        common: &str,
        id: &str,
        args: &[&str],
    ) -> io::Result<()> {
        let Some(client) = self.0 else {
            return self.git(checkout, args).map(drop);
        };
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
        let result = client.process(checkout, &argv, 28_000)?;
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
        let admin = normalize_posix(admin.trim_end_matches('\n'))?;
        let worktrees = join_posix(common, "worktrees");
        if admin.rsplit_once('/').map(|(parent, _)| parent) != Some(worktrees.as_str()) {
            return Err(invalid(
                "Git did not identify a linked worktree for this creation.",
            ));
        }
        source_files::literal_directory(client, &admin)?;
        let path = join_posix(&admin, RECEIPT);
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
        destination: &str,
        root: Option<&str>,
        project: &str,
    ) -> io::Result<()> {
        let client = self.0.ok_or_else(|| invalid("Expected a remote source."))?;
        normalize_posix(destination)?;
        if let Some(root) = root {
            normalize_posix(root)?;
            source_files::literal_directory(client, root)?;
            source_files::ensure_remote_directory(client, &join_posix(root, project))?;
        }
        if !self.remote_missing(destination)? {
            return Err(invalid("The destination already exists."));
        }
        Ok(())
    }

    /// Requires a literal reachable parent before interpreting absence.
    pub fn remote_missing(&self, destination: &str) -> io::Result<bool> {
        let client = self.0.ok_or_else(|| invalid("Expected a remote source."))?;
        let (parent, name) = destination
            .rsplit_once('/')
            .filter(|(_, name)| !name.is_empty())
            .ok_or_else(|| invalid("Expected a destination parent and name."))?;
        let parent = if parent.is_empty() { "/" } else { parent };
        Ok(!source_files::directory_names(client, parent)?
            .iter()
            .any(|file| file == name))
    }
}
