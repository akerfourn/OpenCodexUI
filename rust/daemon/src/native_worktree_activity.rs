use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::application_wire::invalid;
use crate::native_profile::string;
use crate::native_runtime::{Connected, Context, required};

/// Coordinates source-owned directory maintenance with live commands across native instances.
pub(crate) fn source_guard(context: &Context, source: &str, exclusive: bool) -> io::Result<File> {
    source_cache_guard(&context.cache, source, exclusive)
}

/// Coordinates a cache-owned mutation with source work that is running in another daemon.
pub(crate) fn source_cache_guard(cache: &Path, source: &str, exclusive: bool) -> io::Result<File> {
    let digest = format!("{:x}", Sha256::digest(source.as_bytes()));
    lock_file(
        cache,
        &format!(".workspace-source-{digest}.lock"),
        exclusive,
        "Finish workspace maintenance or managed commands before continuing.",
    )
}

/// Prevents another native application connection from opening a source during CLI replacement.
pub(crate) fn source_update_guard(cache: &Path, source: &str, exclusive: bool) -> io::Result<File> {
    let digest = format!("{:x}", Sha256::digest(source.as_bytes()));
    lock_file(
        cache,
        &format!(".source-update-{digest}.lock"),
        exclusive,
        "SOURCE_UPDATING: Wait for this source's Codex update to finish.",
    )
}

/// Serializes Git mutations in one checkout while allowing managed commands to run there.
pub(crate) fn git_guard(context: &Context, source: &str, path: &str) -> io::Result<File> {
    let digest = format!("{:x}", Sha256::digest(json!([source, path]).to_string()));
    lock_file(
        &context.cache,
        &format!(".workspace-git-{digest}.lock"),
        true,
        "Another Git operation is running in this checkout.",
    )
}

/// Serializes context synchronization and isolated policy updates for the same checkout.
pub(crate) fn project_config_guard(
    context: &Context,
    source: &str,
    root: &str,
) -> io::Result<File> {
    let digest = format!("{:x}", Sha256::digest(json!([source, root]).to_string()));
    lock_file(
        &context.cache,
        &format!(".workspace-config-{digest}.lock"),
        true,
        "Another OpenCodexUI operation is updating the project's Codex configuration.",
    )
}

/// Identifies the independently bounded inspections of a source filesystem.
pub(crate) enum Measurement {
    DiskUsage,
    Changes,
}

/// Keeps metadata scans within the source concurrency limits shared by desktop instances.
pub(crate) fn measurement_slot(
    context: &Context,
    source: &str,
    measurement: Measurement,
) -> io::Result<File> {
    let (kind, limit, message) = match measurement {
        Measurement::DiskUsage => (
            "disk",
            2,
            "Two workspace size measurements are already running on this source.",
        ),
        Measurement::Changes => (
            "changes",
            3,
            "Workspace change checks are already running on this source.",
        ),
    };
    let digest = format!("{:x}", Sha256::digest(source.as_bytes()));
    for slot in 0..limit {
        let name = format!(".workspace-measurement-{kind}-{digest}-{slot}.lock");
        match lock_file(&context.cache, &name, true, message) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            result => return result,
        }
    }
    Err(busy(message))
}

/// Serializes a workspace observation through the publication of its SQLite baseline.
pub(crate) fn observation_guard(context: &Context, workspace: &str) -> io::Result<File> {
    let digest = format!("{:x}", Sha256::digest(workspace.as_bytes()));
    lock_file(
        &context.cache,
        &format!(".workspace-observation-{digest}.lock"),
        true,
        "A change check is already running for this workspace.",
    )
}

/// Serializes retries and cancellation for the same draft across native application processes.
pub(crate) fn discussion_guard(context: &Context, key: &str, wait: bool) -> io::Result<File> {
    let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
    let name = format!(".discussion-draft-{digest}.lock");
    let deadline = Instant::now() + crate::native_sessions::CALL_TIMEOUT;
    loop {
        if context.is_stopping() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "The application is closing.",
            ));
        }
        let result = lock_file(
            &context.cache,
            &name,
            true,
            "Discussion creation is still in progress.",
        );
        if wait
            && Instant::now() < deadline
            && result
                .as_ref()
                .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        {
            std::thread::sleep(Duration::from_millis(25));
        } else {
            return result;
        }
    }
}

/// Holds a profile-owned lock for the lifetime of the calling operation.
fn lock_file(cache: &Path, name: &str, exclusive: bool, message: &str) -> io::Result<File> {
    let cache = cache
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
    client.require_debugger_idle(paths)?;
    let targets = inspect(client, paths)?;
    for id in &targets {
        unsubscribe(client, id)?;
    }
    if !targets.is_empty() && !inspect(client, paths)?.is_empty() {
        return Err(busy("Another client still holds a workspace conversation."));
    }
    Ok(())
}

/// Releases an idle conversation before changing the directory or policy it will resume with.
pub(crate) fn unsubscribe(client: &Connected<'_>, id: &str) -> io::Result<()> {
    let reply = client.call("opencodex/thread/unsubscribe", json!({"threadId":id}))?;
    if !matches!(
        reply["status"].as_str(),
        Some("unsubscribed" | "notLoaded" | "notSubscribed")
    ) {
        return Err(invalid("Could not unload the workspace conversation."));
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
