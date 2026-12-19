use std::fs::File;
use std::io;
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use std::{fs, thread};

use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::child_process::capture;
use crate::native_profile::write_connection;
use crate::native_runtime::{Context, source_snapshots_with_release};
use crate::native_source_update::{self, ReleaseCheck};
use crate::native_worktree_activity::source_update_guard;
use crate::source_launch::{Launch, local_candidates};

const MINIMUM: [u64; 3] = [0, 148, 0];
const MINIMUM_VERSION: &str = "0.148.0";
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const PROBE_BATCH: usize = 8;

struct Detection {
    version: Option<String>,
    error: Option<String>,
}

/// Refreshes source diagnostics on explicit catalogue reload while startup can use the cache alone.
pub(crate) fn refresh_catalogue(context: &Context) -> io::Result<(Value, ReleaseCheck)> {
    let sources = Source::list(&context.cache)?;
    let mut db = write_connection(&context.cache)?;
    for batch in sources.chunks(PROBE_BATCH) {
        let results = parallel_map(batch, |source| -> io::Result<Option<(File, Detection)>> {
            let guard = match source_update_guard(&context.cache, &source.id, false) {
                Ok(guard) => guard,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(error) => return Err(error),
            };
            native_source_update::detect_installation(context, source);
            let detection = probe(Launch::version(source, &context.settings));
            Ok(Some((guard, detection)))
        })?
        .into_iter()
        .collect::<io::Result<Vec<_>>>()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        // Keep the probe locks through the commit so an update cannot be overwritten by old evidence.
        for (source, result) in batch.iter().zip(&results) {
            let Some((_guard, detection)) = result else {
                continue;
            };
            match source.verify_current(&tx) {
                Ok(()) => record(&tx, &source.id, detection)?,
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => {}
                Err(error) => return Err(error),
            }
        }
        tx.commit().map_err(io::Error::other)?;
    }
    let sources = Source::list(&context.cache)?;
    let release = native_source_update::cached_release(context)?;
    let mut value = source_snapshots_with_release(context, &sources, &release)?;
    let commands = candidates()?;
    for (source, snapshot) in sources
        .iter()
        .zip(value.as_array_mut().into_iter().flatten())
    {
        resolve_command(context, source, snapshot);
        snapshot["commandCandidates"] = commands.clone();
    }
    Ok((value, release))
}

/// Updates the selected source's detection result even if no app-server can be started.
pub(crate) fn refresh(context: &Context, source_id: &str) -> io::Result<()> {
    let _guard = source_update_guard(&context.cache, source_id, false)?;
    let source = Source::select(&context.cache, Some(source_id), &context.settings)?;
    native_source_update::detect_installation(context, &source);
    refresh_version(context, &source).map(drop)
}

/// Persists a probe and returns an installed version only from a successfully executed CLI.
pub(crate) fn refresh_version(context: &Context, source: &Source) -> io::Result<Option<String>> {
    let result = probe(Launch::version(source, &context.settings));
    write_if_current(context, source, &result)?;
    let available =
        cached_status(result.version.as_deref(), result.error.as_deref(), None) != "unavailable";
    Ok(result.version.filter(|_| available))
}

/// Records a successful handshake and the version when the engine advertises one.
pub(crate) fn record_connection(
    context: &Context,
    source: &Source,
    user_agent: &Value,
) -> io::Result<()> {
    let version = user_agent.as_str().and_then(parse_version);
    if let Some(version) = version {
        return write_if_current(context, source, &Detection::identified(version));
    }
    let mut db = write_connection(&context.cache)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    source.verify_current(&tx)?;
    tx.execute(
        "UPDATE sources SET last_detected_codex_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'),
        last_detection_error=CASE WHEN last_detected_codex_version IS NULL THEN NULL ELSE last_detection_error END
        WHERE id=?",
        [&source.id],
    ).map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)
}

/// Returns the actual preferences for native launchers and the saved remote configuration for remote launchers.
pub(crate) fn resolve_command(context: &Context, source: &Source, snapshot: &mut Value) {
    if matches!(source.kind.as_str(), "local" | "custom")
        && let Ok(launch) = Launch::host_cli(source, &context.settings)
        && launch.args.is_empty()
    {
        snapshot["resolvedCommand"] = json!(launch.executable.to_string_lossy());
    }
}

/// Lists local executable candidates with their actual versions and symlink targets.
pub(crate) fn candidates() -> io::Result<Value> {
    let candidates = local_candidates();
    let mut values = Vec::new();
    let checked = now()?;
    for batch in candidates.chunks(PROBE_BATCH) {
        values.extend(parallel_map(batch, |executable| {
            let path = Path::new(executable);
            let link = fs::symlink_metadata(path).ok()
                .filter(|metadata| metadata.is_symlink())
                .and_then(|_| path.canonicalize().ok());
            let detection = probe(Ok(Launch { executable: executable.clone(), args: vec!["--version".into()] }));
            json!({"command":executable.to_string_lossy(),"linkTarget":link,
                "codex":{"version":detection.version,"message":detection.error,"checkedAt":checked,
                    "status":cached_status(detection.version.as_deref(), detection.error.as_deref(),Some(&checked))}})
        })?);
    }
    Ok(json!(values))
}

/// Derives availability from persisted CLI or handshake evidence without touching the source.
pub(crate) fn cached_status(
    version: Option<&str>,
    error: Option<&str>,
    checked: Option<&str>,
) -> &'static str {
    if let Some(message) = error {
        if version.is_some()
            && message.starts_with("Codex CLI ")
            && message.contains(" is older than required ")
        {
            return "outdated";
        }
        return "unavailable";
    }
    if version.is_some() || checked.is_some_and(|value| !value.is_empty()) {
        return "ready";
    }
    "unavailable"
}

/// Runs a bounded version command through the selected source's configured launcher.
fn probe(launch: io::Result<Launch>) -> Detection {
    let result = match launch.and_then(|launch| {
        let mut command = Command::new(launch.executable);
        command.args(launch.args);
        capture(command, PROBE_TIMEOUT, 64 * 1024)
    }) {
        Ok(result) => result,
        Err(error) => {
            return Detection {
                version: None,
                error: Some(format!("Unable to check Codex CLI: {error}")),
            };
        }
    };
    let stdout = String::from_utf8_lossy(&result.stdout.bytes);
    let stderr = String::from_utf8_lossy(&result.stderr.bytes);
    let version = parse_version(&stdout).or_else(|| parse_version(&stderr));
    if !result.status.success() {
        return Detection {
            version: version.map(str::to_owned),
            error: Some(format!("Codex CLI exited with {}.", result.status)),
        };
    }
    match version {
        Some(version) => Detection::identified(version),
        None => Detection {
            version: None,
            error: Some("Codex CLI version could not be detected.".into()),
        },
    }
}

impl Detection {
    /// Marks versions using the same numeric threshold as the legacy Codex client.
    fn identified(version: &str) -> Self {
        let outdated = numeric_version(version).is_some_and(|parts| parts < MINIMUM);
        let error = outdated
            .then(|| format!("Codex CLI {version} is older than required {MINIMUM_VERSION}."));
        Self {
            version: Some(version.into()),
            error,
        }
    }
}

/// Finds a numeric version with an optional prerelease or build suffix in a tool/version string.
fn parse_version(value: &str) -> Option<&str> {
    value
        .split(|character: char| {
            !character.is_ascii_alphanumeric() && !matches!(character, '.' | '-' | '+')
        })
        .map(|word| word.strip_prefix('v').unwrap_or(word).trim_end_matches('.'))
        .find(|version| numeric_version(version).is_some())
}

/// Reads the comparable version fields shared by installed and current-release diagnostics.
pub(crate) fn numeric_version(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split(['-', '+']).next()?.split('.').map(str::parse);
    let numbers = [
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    ];
    parts.next().is_none().then_some(numbers)
}

/// Writes one source's evidence after verifying that the probed endpoint is still current.
fn write_if_current(context: &Context, source: &Source, result: &Detection) -> io::Result<()> {
    let mut db = write_connection(&context.cache)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    source.verify_current(&tx)?;
    record(&tx, &source.id, result)?;
    tx.commit().map_err(io::Error::other)
}

/// Stores the legacy detection columns without changing source settings or ownership.
fn record(db: &Connection, source: &str, detection: &Detection) -> io::Result<()> {
    db.execute(
        "UPDATE sources SET last_detected_codex_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'),
        last_detected_codex_version=?2,last_detection_error=?3 WHERE id=?1",
        params![source, detection.version, detection.error],
    )
    .map_err(io::Error::other)?;
    Ok(())
}

/// Runs one probe batch while keeping results in catalogue order.
fn parallel_map<T: Sync, R: Send>(items: &[T], map: impl Fn(&T) -> R + Sync) -> io::Result<Vec<R>> {
    thread::scope(|scope| {
        let map = &map;
        let workers: Vec<_> = items
            .iter()
            .map(|item| scope.spawn(move || map(item)))
            .collect();
        workers
            .into_iter()
            .map(|worker| {
                worker
                    .join()
                    .map_err(|_| io::Error::other("Codex CLI probe interrupted."))
            })
            .collect()
    })
}

/// Uses the persisted SQLite timestamp format for source and candidate diagnostics.
fn now() -> io::Result<String> {
    Connection::open_in_memory()
        .and_then(|db| {
            db.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
                row.get(0)
            })
        })
        .map_err(io::Error::other)
}
