use std::collections::HashSet;

use serde_json::{Value, json};

use crate::native_runtime::Context;
use crate::native_tools::Git;

use super::{Failure, FileResult, WorkspaceScope};

const MAX_PATHS: usize = 200;
const MAX_PATH_UNITS: usize = 4096;
const MAX_BATCH_BYTES: usize = 12_000;

/// Checks literal paths in the verified worktree using Git on the owning source.
pub(super) fn check(context: &Context, scope: &WorkspaceScope, paths: &Value) -> FileResult<Value> {
    let paths = candidates(paths)?;
    if paths.is_empty() {
        return Ok(json!([]));
    }
    let git = Git::for_checkout(context, scope.root.clone(), &scope.source)?;
    let repository = git.run(&["rev-parse", "--is-inside-work-tree"])?;
    if !repository.success || repository.stdout.trim() != "true" {
        return Ok(json!([]));
    }
    let mut batch = Vec::new();
    let mut ignored = Vec::new();
    let mut seen = HashSet::new();
    for path in paths.into_iter().filter(|path| seen.insert(*path)) {
        if !batch.is_empty() && batch.len() + path.len() + 1 > MAX_BATCH_BYTES {
            run_batch(&git, &mut batch, &mut ignored)?;
        }
        batch.extend(path.as_bytes());
        batch.push(0);
    }
    if !batch.is_empty() {
        run_batch(&git, &mut batch, &mut ignored)?;
    }
    Ok(json!(ignored))
}

/// Prepares the finite input set, rejecting root paths and traversal on every host.
fn candidates(paths: &Value) -> FileResult<Vec<&str>> {
    let invalid = || {
        Failure::new(
            "invalidPath",
            "Ignored-file checks require at most 200 workspace-relative paths.",
        )
    };
    paths
        .as_array()
        .filter(|paths| paths.len() <= MAX_PATHS)
        .ok_or_else(invalid)?
        .iter()
        .map(|path| path.as_str().filter(|path| valid(path)).ok_or_else(invalid))
        .collect()
}

/// Handles Windows-style separators for validation without changing the source filename.
fn valid(path: &str) -> bool {
    let bytes = path.as_bytes();
    !bytes.is_empty()
        && path.encode_utf16().count() <= MAX_PATH_UNITS
        && !path.contains('\0')
        && !path.starts_with(['/', '\\'])
        && !matches!(bytes, [drive, b':', ..] if drive.is_ascii_alphabetic())
        && !path.split(['/', '\\']).any(|part| part == "..")
}

/// Passes NUL-delimited input so spaces, newlines and leading dashes stay literal.
fn run_batch(git: &Git<'_>, batch: &mut Vec<u8>, ignored: &mut Vec<String>) -> FileResult<()> {
    let args = ["check-ignore", "-z", "--stdin"];
    let result = git
        .capture_with_input(&args, 1_000_000, Some(batch))?
        .require_complete()?;
    if !matches!(result.exit_code(), 0 | 1) {
        result.require_success()?;
        return Err(Failure::new(
            "unavailable",
            "Git did not complete the ignored-file check.",
        ));
    }
    let candidates: HashSet<_> = batch
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .collect();
    ignored.extend(
        result
            .stdout
            .split('\0')
            .filter(|path| candidates.contains(path.as_bytes()))
            .map(str::to_owned),
    );
    batch.clear();
    Ok(())
}
