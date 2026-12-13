use serde_json::Value;
use std::path::{Component, Path, PathBuf};
use std::process::Output;
use std::{fs, io};

use crate::application_wire::invalid;
use crate::child_process;
use crate::source_paths::{SourcePaths, normalize_posix};

pub(crate) struct Checkout {
    pub path: String,
    pub head: String,
    pub branch: Option<String>,
    pub unavailable: bool,
    pub locked_reason: Option<String>,
    pub bare: bool,
}

/// Accepts only actual directory hierarchies, refusing junctions and symbolic links.
pub(crate) fn literal_directory(path: &Path) -> io::Result<()> {
    lexical_absolute(path)?;
    for directory in path.ancestors() {
        let metadata = fs::symlink_metadata(directory)?;
        if !metadata.is_dir() || is_link(&metadata) {
            return Err(invalid(
                "Expected a literal directory without symbolic links.",
            ));
        }
    }
    Ok(())
}

/// Detects Windows reparse points as well as symlinks on other platforms.
pub(crate) fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

/// Checks that an existing managed file is not a symbolic link or reparse point.
pub(crate) fn literal_file(path: &Path) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    Ok(metadata.is_file() && !is_link(&metadata))
}

/// Canonicalizes a directory and strips the Windows namespace used by the OS API.
pub(crate) fn native_path(path: &Path) -> io::Result<String> {
    lexical_absolute(&path.canonicalize()?)
}

/// Preserves a native absolute path while rejecting unresolved traversal.
pub(crate) fn lexical_absolute(path: &Path) -> io::Result<String> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(invalid("Expected a literal absolute path."));
    }
    let normalized = path.components().collect::<PathBuf>();
    let text = normalized
        .to_str()
        .ok_or_else(|| invalid("Unsupported non-UTF-8 path."))?;
    #[cfg(windows)]
    {
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return Ok(format!(r"\\{unc}"));
        }
        Ok(text
            .strip_prefix(r"\\?\")
            .unwrap_or(text)
            .replace('/', "\\"))
    }
    #[cfg(not(windows))]
    Ok(text.to_owned())
}

/// Compares paths using the current source's native path conventions.
pub(crate) fn same_path(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.replace('/', "\\")
            .eq_ignore_ascii_case(&right.replace('/', "\\"))
    } else {
        left == right
    }
}

/// Tests literal ancestry without treating similarly named siblings as descendants.
pub(crate) fn path_within(candidate: &str, base: &str) -> bool {
    Path::new(candidate)
        .ancestors()
        .skip(1)
        .filter_map(Path::to_str)
        .any(|parent| same_path(parent, base))
}

/// Requires explicit trust and rejects conflicting trust aliases.
pub(crate) fn trusted(projects: &Value, checkout: &str) -> bool {
    let mut matches = projects
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(path, _)| same_path(path, checkout))
        .peekable();
    matches.peek().is_some() && matches.all(|(_, project)| project["trust_level"] == "trusted")
}

/// Resolves the canonical shared Git directory of a literal checkout.
pub(crate) fn repository(checkout: &str) -> io::Result<String> {
    literal_directory(Path::new(checkout))?;
    native_path(Path::new(
        git(
            checkout,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?
        .trim_end_matches(['\r', '\n']),
    ))
}

/// Reads Git's NUL-delimited inventory without reinterpreting directory names.
pub(crate) fn inventory(checkout: &str) -> io::Result<Vec<Checkout>> {
    let output = git(checkout, &["worktree", "list", "--porcelain", "-z"])?;
    parse_inventory(&output, SourcePaths::Host)
}

/// Reads the frozen registry while the checkout links may still need repair.
pub(crate) fn inventory_at(checkout: &str, common: &str) -> io::Result<Vec<Checkout>> {
    let output = git(
        checkout,
        &["--git-dir", common, "worktree", "list", "--porcelain", "-z"],
    )?;
    parse_inventory(&output, SourcePaths::Host)
}

/// Parses the same complete registry format for normal inspection and recovery.
pub(crate) fn parse_inventory(output: &str, paths: SourcePaths) -> io::Result<Vec<Checkout>> {
    if !output.ends_with("\0\0") {
        return Err(invalid("Git worktree inventory is incomplete."));
    }
    let mut entries = Vec::new();
    for block in output.split_terminator("\0\0") {
        let mut fields = block.split('\0');
        let path = fields
            .next()
            .and_then(|field| field.strip_prefix("worktree "))
            .ok_or_else(|| invalid("Git worktree inventory contains an invalid entry."))?;
        let mut entry = Checkout {
            path: match paths {
                SourcePaths::Host => lexical_absolute(Path::new(path))?,
                SourcePaths::Posix => normalize_posix(path)?,
            },
            head: String::new(),
            branch: None,
            unavailable: false,
            locked_reason: None,
            bare: false,
        };
        for field in fields {
            if let Some(head) = field.strip_prefix("HEAD ") {
                entry.head = head.to_owned();
            }
            if let Some(branch) = field.strip_prefix("branch ") {
                entry.branch = Some(branch.to_owned());
            }
            if field == "bare" || field.starts_with("prunable") {
                entry.unavailable = true;
            }
            if field == "bare" {
                entry.bare = true;
            }
            if field == "locked" {
                entry.locked_reason = Some(String::new());
            } else if let Some(reason) = field.strip_prefix("locked ") {
                entry.locked_reason = Some(reason.into());
            }
        }
        entries.push(entry);
    }
    Ok(entries)
}

/// Confirms the directory is the checkout root and is attached to the expected repository.
pub(crate) fn is_checkout_root(path: &str) -> io::Result<bool> {
    let top = git(path, &["rev-parse", "--show-toplevel"])?;
    Ok(same_path(
        &native_path(Path::new(top.trim_end_matches(['\r', '\n'])))?,
        &native_path(Path::new(path))?,
    ))
}

/// Resolves the canonical main or linked worktree administrative directory.
pub(crate) fn administrative_path(path: &str) -> io::Result<String> {
    native_path(Path::new(
        git(path, &["rev-parse", "--absolute-git-dir"])?.trim_end_matches(['\r', '\n']),
    ))
}

/// Invokes Git with explicit arguments under the verified local checkout.
pub(crate) fn git(checkout: &str, args: &[&str]) -> io::Result<String> {
    let output = git_output(checkout, args)?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    String::from_utf8(output.stdout).map_err(io::Error::other)
}

/// Retains a Git exit code as evidence for durable workspace operations.
pub(crate) fn git_output(checkout: &str, args: &[&str]) -> io::Result<Output> {
    let mut command = crate::native_tools::git_command();
    command
        .current_dir(checkout)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["-c", "core.fsmonitor=false"])
        .args(args);
    child_process::hide_window(&mut command);
    command.output()
}
