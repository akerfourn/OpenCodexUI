use std::io;

use serde_json::{Value, json};

use super::validate_ref;
use crate::application_wire::invalid;
use crate::native_tools::Git;

/// Reads one bounded page of the checkout's history, with one extra row for pagination.
pub(super) fn log(git: &Git<'_>, request: &Value) -> io::Result<Value> {
    let limit = request["limit"].as_f64().unwrap_or(50.0).clamp(1.0, 100.0) as usize;
    let skip = request["skip"]
        .as_f64()
        .unwrap_or_default()
        .clamp(0.0, f64::from(i32::MAX)) as u32;
    let result = git.checked(&[
        "log",
        "-z",
        "--decorate=short",
        &format!("--max-count={}", limit + 1),
        &format!("--skip={skip}"),
        "--format=%H%x00%h%x00%an%x00%ae%x00%aI%x00%s%x00%D",
        "--",
    ])?;
    let mut commits = log_entries(&result.stdout)?;
    let has_more = commits.len() > limit;
    commits.truncate(limit);
    Ok(json!({"commits":commits,"hasMore":has_more}))
}

/// Parses fixed-width NUL-delimited rows so tabs in commit subjects remain intact.
fn log_entries(output: &str) -> io::Result<Vec<Value>> {
    if !output.is_empty() && !output.ends_with('\0') {
        return Err(invalid("Git log output is incomplete."));
    }
    let fields = output.split_terminator('\0').collect::<Vec<_>>();
    fields
        .chunks(7)
        .map(|row| match row {
            [hash, short, name, email, date, subject, refs] => {
                object_id(hash)?;
                let refs = refs
                    .split(',')
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .collect::<Vec<_>>();
                Ok(
                    json!({"hash":hash,"shortHash":short,"authorName":name,"authorEmail":email,
                "authoredAt":(!date.is_empty()).then_some(date),"subject":subject,"refs":refs}),
                )
            }
            _ => Err(invalid("Git returned an incomplete commit row.")),
        })
        .collect()
}

/// Resolves a requested revision once and reads a commit message and its file inventory.
pub(super) fn commit_details(git: &Git<'_>, revision: &str) -> io::Result<Value> {
    let revision = revision.trim();
    if revision.is_empty() || revision.starts_with('-') || revision.contains('\0') {
        return Err(invalid("Commit hash is required."));
    }
    let resolved = git.checked(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{revision}^{{commit}}"),
    ])?;
    let hash = object_id(&resolved.stdout)?;
    let message = git.checked(&["show", "-s", "--format=%B", hash, "--"])?;
    let changes = git.checked(&[
        "show",
        "--format=",
        "--name-status",
        "--find-renames",
        "-z",
        hash,
        "--",
    ])?;
    Ok(
        json!({"hash":revision,"message":message.stdout.trim(),"files":file_changes(&changes.stdout)?}),
    )
}

/// Reads rename and copy pairs without quoting or splitting path names on whitespace.
fn file_changes(output: &str) -> io::Result<Vec<Value>> {
    if !output.is_empty() && !output.ends_with('\0') {
        return Err(invalid("Git change inventory is incomplete."));
    }
    let mut fields = output.split_terminator('\0');
    let mut changes = Vec::new();
    while let Some(code) = fields.next() {
        let status = match code.as_bytes().first() {
            Some(b'A') => "added",
            Some(b'M' | b'T') => "modified",
            Some(b'D') => "deleted",
            Some(b'R') => "renamed",
            Some(b'C') => "copied",
            Some(b'U') => "conflicted",
            _ => "unknown",
        };
        let first = change_path(fields.next())?;
        let (original, path) = if matches!(status, "renamed" | "copied") {
            (Some(first), change_path(fields.next())?)
        } else {
            (None, first)
        };
        changes.push(json!({"status":status,"path":path,"originalPath":original}));
    }
    Ok(changes)
}

/// Refuses truncated paths in a Git file inventory.
fn change_path(path: Option<&str>) -> io::Result<&str> {
    path.filter(|path| !path.is_empty())
        .ok_or_else(|| invalid("Git change inventory is incomplete."))
}

/// Counts commits after an exact local tag, independent of similarly named branches.
pub(super) fn commits_since_tag(git: &Git<'_>, tag: &str) -> io::Result<Value> {
    let reference = format!("refs/tags/{}", tag.trim());
    validate_ref(git, &reference)?;
    let range = format!("{reference}..HEAD");
    let result = git.checked(&["rev-list", "--count", &range, "--"])?;
    let count = result
        .stdout
        .trim()
        .parse::<u64>()
        .map_err(|_| invalid("Unable to read commit count since tag."))?;
    Ok(json!(count))
}

/// Only accepts complete object IDs before using them as fixed Git arguments.
pub(super) fn object_id(output: &str) -> io::Result<&str> {
    let id = output.trim_end_matches(['\r', '\n']);
    if !matches!(id.len(), 40 | 64) || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid("Git did not report a complete object ID."));
    }
    Ok(id)
}
