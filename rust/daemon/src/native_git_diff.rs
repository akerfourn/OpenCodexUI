use std::io;

use serde_json::{Value, json};

use super::{history, relative_path};
use crate::application_wire::invalid;
use crate::native_runtime::required;
use crate::native_tools::Git;

const MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
const CAP: usize = MAX_FILE_BYTES + 64 * 1024;

enum Blob {
    Text(String),
    Issue(&'static str),
}

/// Returns the index and HEAD snapshots consumed by the renderer's diff editor.
pub(super) fn read(git: &Git<'_>, request: &Value) -> io::Result<Value> {
    let path = relative_path(git, required(request, "path")?, false)?;
    let staged = match required(request, "comparison")? {
        "workingTree" => false,
        "staged" => true,
        _ => {
            return Err(invalid(
                "Git diff requires a working tree or staged comparison.",
            ));
        }
    };
    if let Some(issue) = diff_issue(git, &path, staged)? {
        return Ok(issue_result(issue));
    }
    let index = format!(":./{path}");
    let original = if staged {
        format!("HEAD:./{path}")
    } else {
        index.clone()
    };
    let original = match read_blob(git, &original)? {
        Blob::Text(text) => text,
        Blob::Issue(issue) => return Ok(issue_result(issue)),
    };
    let modified = if staged {
        match read_blob(git, &index)? {
            Blob::Text(text) => Some(text),
            Blob::Issue(issue) => return Ok(issue_result(issue)),
        }
    } else {
        None
    };
    Ok(json!({"originalContent":original,"modifiedContent":modified,"issue":null}))
}

/// Identifies unresolved or binary changes before requesting file content.
fn diff_issue(git: &Git<'_>, path: &str, staged: bool) -> io::Result<Option<&'static str>> {
    let unmerged = git.checked(&[
        "--literal-pathspecs",
        "ls-files",
        "--unmerged",
        "-z",
        "--",
        path,
    ])?;
    if !unmerged.stdout.is_empty() {
        return Ok(Some("conflicted"));
    }
    let mut args = vec![
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--numstat",
        "-z",
    ];
    if staged {
        args.push("--cached");
    }
    args.extend(["--", path]);
    let result = git.capture(&args, CAP)?.require_success()?;
    if result
        .stdout
        .split('\0')
        .any(|entry| entry.starts_with("-\t-\t"))
    {
        return Ok(Some("binary"));
    }
    if result.stdout_capped {
        return Ok(Some("tooLarge"));
    }
    result.require_complete()?;
    Ok(None)
}

/// Reads a bounded immutable Git blob while treating an absent side as empty.
fn read_blob(git: &Git<'_>, reference: &str) -> io::Result<Blob> {
    let object = git.run(&[
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        reference,
    ])?;
    if !object.success {
        return Ok(Blob::Text(String::new()));
    }
    let id = history::object_id(&object.stdout)?;
    let size = git
        .checked(&["cat-file", "-s", id])?
        .stdout
        .trim()
        .parse::<usize>()
        .map_err(|_| invalid("Git did not report the blob size."))?;
    if size > MAX_FILE_BYTES {
        return Ok(Blob::Issue("tooLarge"));
    }
    let result = git
        .capture(&["cat-file", "blob", id], CAP)?
        .require_success()?;
    if result.stdout_capped || result.stdout.len() > MAX_FILE_BYTES {
        return Ok(Blob::Issue("tooLarge"));
    }
    let text = result.require_complete()?.stdout;
    if text.contains('\0') {
        return Ok(Blob::Issue("binary"));
    }
    Ok(Blob::Text(text))
}

/// Keeps unsupported comparisons in the existing renderer result contract.
fn issue_result(issue: &str) -> Value {
    json!({"originalContent":"","modifiedContent":null,"issue":issue})
}
