use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_profile::write_connection;
use crate::native_runtime::{Context, required};
use crate::native_source_detection::{self, numeric_version};
use crate::native_worktree_activity::{source_guard, source_update_guard};
use crate::native_worktree_lifecycle::source_work_pending;
use crate::source_launch::Launch;

mod installer;
mod release;
mod target;

#[cfg(windows)]
pub(crate) use installer::run_gated_updater;
pub(crate) use release::ReleaseCheck;

const UPDATE_TIMEOUT: Duration = Duration::from_secs(600);
const UNSUPPORTED: &str = "Automatic update is only available for standalone Codex installs.";

/// Retains installation evidence between catalogue refreshes without implicitly opening WSL.
#[derive(Default)]
pub(crate) struct Installations(Mutex<BTreeMap<String, Installation>>);

struct Installation {
    key: Value,
    supported: bool,
    message: Option<String>,
}

/// Checks or updates Codex through the standalone daemon using the existing desktop contracts.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    match method {
        "sources.codexRelease.check" => {
            check_release(context, request["force"] == true).map(|check| json!(check))
        }
        "sources.codexUpdate.apply" => apply(context, required(request, "sourceId")?),
        _ => Err(invalid("Unknown Codex update request.")),
    }
}

/// Refreshes release information and source diagnostics using the legacy cache lifetime.
pub(crate) fn check_release(context: &Context, force: bool) -> io::Result<ReleaseCheck> {
    release::refresh(context, force)?;
    let (sources, check) = native_source_detection::refresh_catalogue(context)?;
    context.emit(json!({"type":"sources.updated","sources":sources,
        "defaultSourceId":context.settings["defaultSourceId"],"codexReleaseCheck":check}))?;
    Ok(check)
}

/// Reads the cached release check for catalogue and application settings events.
pub(crate) fn cached_release(context: &Context) -> io::Result<ReleaseCheck> {
    release::cached(context)
}

/// Resolves installation eligibility alongside explicit source detection requests.
pub(crate) fn detect_installation(context: &Context, source: &Source) {
    let resolution = target::resolve(source, &context.settings);
    let supported = resolution.as_ref().is_ok_and(Option::is_some);
    let message = resolution.err().map(|error| error.to_string());
    let record = Installation {
        key: installation_key(context, source),
        supported,
        message,
    };
    if let Ok(mut entries) = context.source_installations.0.lock() {
        entries.insert(source.id.clone(), record);
    }
}

/// Maps the verified installation and installed version onto the desktop update indicator.
pub(crate) fn update_status(
    context: &Context,
    source: &Source,
    codex: &Value,
    release: &ReleaseCheck,
) -> Value {
    let key = installation_key(context, source);
    let (supported, message) = context
        .source_installations
        .0
        .lock()
        .ok()
        .and_then(|entries| {
            let found = entries.get(&source.id).filter(|entry| entry.key == key)?;
            Some((found.supported, found.message.clone()))
        })
        .unwrap_or_default();
    if !supported {
        return status(
            false,
            false,
            release,
            message.as_deref().or(Some(UNSUPPORTED)),
        );
    }
    if let Some(error) = &release.error {
        return status(true, false, release, Some(error));
    }
    let available = version_pair(codex["version"].as_str(), release.latest_version.as_deref())
        .map(|(installed, latest)| latest > installed);
    match available {
        Some(true) => status(true, true, release, None),
        Some(false) => status(true, false, release, Some("Codex is up to date.")),
        None => status(
            true,
            false,
            release,
            Some("Codex update availability could not be determined."),
        ),
    }
}

/// Freezes one source, delegates to the installed CLI, and reconnects only a previously running instance.
fn apply(context: &Context, source_id: &str) -> io::Result<Value> {
    let update_guard = source_update_guard(&context.cache, source_id, true)?;
    let _workspace = source_guard(context, source_id, true)?;
    let source = Source::select(&context.cache, Some(source_id), &context.settings)?;
    if source_work_pending(&write_connection(&context.cache)?, source_id)? {
        return Err(invalid(
            "SOURCE_BUSY: Finish or reconcile the source's workspace operations before updating Codex.",
        ));
    }
    let command = target::resolve(&source, &context.settings)?.ok_or_else(|| {
        invalid("Codex update is only supported for standalone local or WSL sources.")
    })?;
    let release = release::cached(context)?;
    let before = native_source_detection::refresh_version(context, &source)?;
    let resume = context.begin_source_update(source_id)?;
    let updated = install(context, &source, command, before.as_deref(), &release);
    if context.is_stopping() {
        return updated.map(|_| Value::Null);
    }
    let ended = context.end_source_update(source_id);
    drop(update_guard);
    let resumed = if ended.is_ok() && resume {
        context
            .connect(Some(source_id), false, false, false)
            .map(drop)
    } else {
        ended
    };
    detect_installation(context, &source);
    let sources = Source::list(&context.cache)?;
    let snapshots = crate::native_runtime::report_source_ready(context, &sources)?;
    let installed = updated?;
    resumed?;
    let chosen = snapshots
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["id"] == source_id)
        .and_then(|row| row["codex"]["version"].as_str());
    if version_pair(Some(&installed), chosen)
        .is_none_or(|(verified, observed)| verified != observed)
    {
        return Err(invalid(
            "The Codex source reported a different version after the update.",
        ));
    }
    Ok(snapshots)
}

/// Uses the supported launcher and verifies the configured CLI again after the update process completes.
fn install(
    context: &Context,
    source: &Source,
    launcher: Launch,
    before: Option<&str>,
    release: &ReleaseCheck,
) -> io::Result<String> {
    source.verify_current(&write_connection(&context.cache)?)?;
    let result = installer::run(launcher, UPDATE_TIMEOUT, || context.is_stopping())?;
    if !result.status.success() {
        let output = updater_diagnostics(&result.stderr.bytes);
        let message: String = output
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
            .trim()
            .chars()
            .filter(|character| !character.is_control())
            .take(512)
            .collect();
        return Err(io::Error::other(
            format!("Codex update failed with {}. {message}", result.status)
                .trim()
                .to_owned(),
        ));
    }
    let installed = native_source_detection::refresh_version(context, source)?
        .ok_or_else(|| invalid("The updated Codex source version could not be verified."))?;
    if version_pair(before, release.latest_version.as_deref())
        .is_some_and(|(previous, latest)| latest > previous)
        && version_pair(before, Some(&installed))
            .is_none_or(|(previous, current)| current <= previous)
    {
        return Err(invalid(
            "Codex update completed, but this source still reports the old version. Check for a command pinned to an old release.",
        ));
    }
    Ok(installed)
}

/// Preserves native WSL errors, which the Windows launcher can emit as UTF-16LE.
fn updater_diagnostics(bytes: &[u8]) -> Cow<'_, str> {
    let little_endian =
        bytes.starts_with(&[0xff, 0xfe]) || bytes.get(1) == Some(&0) && bytes.get(3) == Some(&0);
    if little_endian {
        let bytes = bytes.strip_prefix(&[0xff, 0xfe]).unwrap_or(bytes);
        let units = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        Cow::Owned(String::from_utf16_lossy(&units))
    } else {
        String::from_utf8_lossy(bytes)
    }
}

/// Invalidates installation evidence whenever the source command or endpoint changes.
fn installation_key(context: &Context, source: &Source) -> Value {
    json!([source.connection_key(), context.settings["codexCommand"]])
}

/// Preserves the legacy numeric comparison of installed and available Codex versions.
fn version_pair(installed: Option<&str>, latest: Option<&str>) -> Option<([u64; 3], [u64; 3])> {
    Some((numeric_version(installed?)?, numeric_version(latest?)?))
}

/// Keeps all update indicator fields present even while installation evidence is being refreshed.
fn status(
    supported: bool,
    available: bool,
    release: &ReleaseCheck,
    message: Option<&str>,
) -> Value {
    json!({"supported":supported,"updateAvailable":available,"latestVersion":release.latest_version,
        "checkedAt":release.checked_at,"message":message})
}
