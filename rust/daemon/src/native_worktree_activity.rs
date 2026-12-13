use std::fs::{File, OpenOptions, TryLockError};
use std::io;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::application_wire::invalid;
use crate::native_profile::string;
use crate::native_runtime::{Connected, Context, required};

/// Coordinates source-owned directory maintenance with live commands across native instances.
pub(crate) fn source_guard(context: &Context, source: &str, exclusive: bool) -> io::Result<File> {
    let digest = format!("{:x}", Sha256::digest(source.as_bytes()));
    lock_file(
        context,
        &format!(".workspace-source-{digest}.lock"),
        exclusive,
        "Finish workspace maintenance or managed commands before continuing.",
    )
}

/// Serializes Git mutations in one checkout while allowing managed commands to run there.
pub(crate) fn git_guard(context: &Context, source: &str, path: &str) -> io::Result<File> {
    let digest = format!("{:x}", Sha256::digest(json!([source, path]).to_string()));
    lock_file(
        context,
        &format!(".workspace-git-{digest}.lock"),
        true,
        "Another Git operation is running in this checkout.",
    )
}

/// Holds a profile-owned lock for the lifetime of the calling operation.
fn lock_file(context: &Context, name: &str, exclusive: bool, message: &str) -> io::Result<File> {
    let cache = context
        .cache
        .parent()
        .ok_or_else(|| invalid("Expected the profile cache directory."))?;
    let path = cache.join(name);
    if crate::native_directory::metadata(&path)?.is_some_and(|metadata| {
        !metadata.is_file() || crate::native_git_worktrees::is_link(&metadata)
    }) {
        return Err(invalid("Expected a literal profile activity lock file."));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let result = if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    match result {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(busy(message)),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Checks live work for a complete set of affected paths before making a directory unavailable.
pub(crate) fn require_idle(client: &Connected<'_>, paths: &[&str]) -> io::Result<()> {
    let targets = inspect(client, paths)?;
    for id in &targets {
        let reply = client.call("opencodex/thread/unsubscribe", json!({"threadId":id}))?;
        if !matches!(
            reply["status"].as_str(),
            Some("unsubscribed" | "notLoaded" | "notSubscribed")
        ) {
            return Err(invalid("Could not unload the workspace conversation."));
        }
    }
    if !targets.is_empty() && !inspect(client, paths)?.is_empty() {
        return Err(busy("Another client still holds a workspace conversation."));
    }
    Ok(())
}

/// Checks the source's full activity inventory, including terminals from other conversations.
fn inspect(client: &Connected<'_>, paths: &[&str]) -> io::Result<Vec<String>> {
    let loaded = client.call("opencodex/thread/loaded/list", json!({"limit":100}))?;
    let mut targets = Vec::new();
    for id in complete_inventory(&loaded)? {
        let id = string(id).ok_or_else(|| invalid("Invalid loaded conversation identity."))?;
        let reply = client.call(
            "opencodex/thread/read",
            json!({"threadId":id,"includeTurns":false}),
        )?;
        let thread = &reply["thread"];
        if thread["id"] != id {
            return Err(invalid("Loaded conversation identity changed."));
        }
        if thread["status"]["type"] != "idle" {
            return Err(busy(
                "Finish active conversations before workspace maintenance.",
            ));
        }
        let terminals = client.call(
            "opencodex/thread/backgroundTerminals/list",
            json!({"threadId":id,"limit":100}),
        )?;
        for terminal in complete_inventory(&terminals)? {
            let cwd = required(terminal, "cwd")?;
            if source_contains(client, paths, cwd)? {
                return Err(busy("Stop terminals in the workspace before maintenance."));
            }
        }
        if source_contains(client, paths, required(thread, "cwd")?)? {
            targets.push(id.into());
        }
    }
    Ok(targets)
}

/// Tests activity paths using the filesystem of the reported terminals and conversations.
fn source_contains(client: &Connected<'_>, paths: &[&str], candidate: &str) -> io::Result<bool> {
    for path in paths {
        if client.paths.contains(path, candidate)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Rejects partial inventories so absence can be used as evidence.
fn complete_inventory(reply: &Value) -> io::Result<&[Value]> {
    if reply.get("nextCursor") != Some(&Value::Null) {
        return Err(invalid("Source activity inventory is incomplete."));
    }
    reply["data"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| invalid("Source activity inventory is unavailable."))
}

/// Distinguishes confirmed activity from uncertain or invalid inspection.
pub(crate) fn busy(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, message)
}
