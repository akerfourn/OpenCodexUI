use std::io;
use std::path::Path;
use std::time::Duration;

#[cfg(windows)]
use aws_lc_rs as _;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::json_file::JsonFile;
use crate::native_runtime::{Context, required};

const RELEASE_URL: &str = "https://api.github.com/repos/openai/codex/releases/latest";
const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
const RELEASE_BODY_LIMIT: u64 = 512 * 1024;

/// Keeps the same persisted fields and timestamp format as the legacy release checker.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReleaseCheck {
    pub latest_version: Option<String>,
    pub checked_at: Option<String>,
    pub error: Option<String>,
}

/// Reads the shared release record without a network request or source initialization.
pub(super) fn cached(context: &Context) -> io::Result<ReleaseCheck> {
    let profile = Path::new(required(&context.options, "userDataPath")?);
    Ok(read(
        &JsonFile::new(profile, "settings.json"),
        &context.settings,
    ))
}

/// Serializes release checks for a profile without holding its settings lock during HTTPS.
pub(super) fn refresh(context: &Context, force: bool) -> io::Result<ReleaseCheck> {
    let profile = Path::new(required(&context.options, "userDataPath")?);
    refresh_with(profile, &context.settings, force, fetch)
}

/// Reads fresh cache state after acquiring the release-check lock and persists only that field.
fn refresh_with(
    profile: &Path,
    preferences: &Value,
    force: bool,
    fetch: impl FnOnce() -> Result<String, String>,
) -> io::Result<ReleaseCheck> {
    let settings = JsonFile::new(profile, "settings.json");
    let guard = JsonFile::new(profile, "codex-release-check.json").open_lock()?;
    guard.lock()?;
    let previous = read(&settings, preferences);
    if !force && fresh(&previous)? {
        return Ok(previous);
    }
    let checked_at = Some(timestamp()?);
    let updated = match fetch() {
        Ok(version) => ReleaseCheck {
            latest_version: Some(version),
            checked_at,
            error: None,
        },
        Err(error) => ReleaseCheck {
            latest_version: None,
            checked_at,
            error: Some(error),
        },
    };
    let settings_guard = settings.open_lock()?;
    settings_guard.lock()?;
    let mut latest = settings.read_checked()?.unwrap_or_else(|| json!({}));
    if !latest.is_object() {
        return Err(invalid("Invalid application settings document."));
    }
    latest["codexReleaseCheck"] = json!(updated);
    settings.write(&latest)?;
    Ok(updated)
}

/// Uses persisted release state where present and application defaults for an empty profile.
fn read(settings: &JsonFile, preferences: &Value) -> ReleaseCheck {
    settings
        .read()
        .and_then(|value| serde_json::from_value(value["codexReleaseCheck"].clone()).ok())
        .or_else(|| serde_json::from_value(preferences["codexReleaseCheck"].clone()).ok())
        .unwrap_or_default()
}

/// Reuses a valid check for an hour, including failed checks to avoid repeated requests on startup.
fn fresh(check: &ReleaseCheck) -> io::Result<bool> {
    let Some(checked_at) = &check.checked_at else {
        return Ok(false);
    };
    let db = Connection::open_in_memory().map_err(io::Error::other)?;
    db.query_row(
        "SELECT COALESCE(julianday(?1) BETWEEN julianday('now','-1 hour') AND julianday('now'), 0)",
        [checked_at],
        |row| row.get::<_, bool>(0),
    )
    .map_err(io::Error::other)
}

/// Uses UTC ISO timestamps understood by both settings implementations.
fn timestamp() -> io::Result<String> {
    Connection::open_in_memory()
        .and_then(|db| {
            db.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
                row.get(0)
            })
        })
        .map_err(io::Error::other)
}

/// Reads the official public release metadata directly from a bounded HTTPS response.
fn fetch() -> Result<String, String> {
    let agent = ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(RELEASE_TIMEOUT))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut response = agent
        .get(RELEASE_URL)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "OpenCodexUI")
        .call()
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!(
            "GitHub release check failed with HTTP {}.",
            response.status().as_u16()
        ));
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(RELEASE_BODY_LIMIT)
        .read_to_vec()
        .map_err(|error| error.to_string())?;
    let payload: Value = serde_json::from_slice(&body).map_err(|error| error.to_string())?;
    payload["tag_name"]
        .as_str()
        .and_then(version)
        .map(str::to_owned)
        .ok_or_else(|| "GitHub release metadata did not contain a Codex version.".into())
}

/// Accepts official release tags containing a numeric version and the legacy optional suffix.
fn version(tag: &str) -> Option<&str> {
    let tag = tag
        .strip_prefix("rust-v")
        .or_else(|| tag.strip_prefix('v'))
        .unwrap_or(tag);
    let base = tag.split(['-', '+']).next()?;
    crate::native_source_detection::numeric_version(base)?;
    let suffix = &tag[base.len()..];
    if !suffix.is_empty()
        && (suffix.len() == 1
            || !suffix[1..]
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.')))
    {
        return None;
    }
    Some(tag)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn test_release_check_should_persist_a_refresh_without_overwriting_a_concurrent_preference() {
        let profile =
            std::env::temp_dir().join(format!("opencodex-release-check-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&profile).unwrap();
        let settings = JsonFile::new(&profile, "settings.json");
        settings
            .write(&json!({"language":"en","codexReleaseCheck":{
                "latestVersion":"0.148.0","checkedAt":"2020-01-01T00:00:00.000Z","error":null
            }}))
            .unwrap();
        let updated = refresh_with(&profile, &Value::Null, false, || {
            settings
                .write(&json!({"language":"fr","codexCommand":"fixture"}))
                .unwrap();
            Ok("0.170.0".into())
        })
        .unwrap();
        let same = refresh_with(&profile, &Value::Null, false, || {
            panic!("a fresh cache needs no fetch")
        })
        .unwrap();
        assert_eq!(updated.latest_version.as_deref(), Some("0.170.0"));
        assert_eq!(same, updated);
        assert_eq!(
            settings.read().unwrap(),
            json!({"language":"fr","codexCommand":"fixture","codexReleaseCheck":updated})
        );
        for file in ["settings.json", "settings.lock", "codex-release-check.lock"] {
            fs::remove_file(profile.join(file)).unwrap();
        }
        fs::remove_dir(profile).unwrap();
    }

    #[test]
    fn test_release_tag_should_only_accept_codex_version_tags() {
        assert_eq!(version("rust-v0.170.0"), Some("0.170.0"));
        assert_eq!(version("v0.170.0-alpha.2"), Some("0.170.0-alpha.2"));
        assert_eq!(version("Codex 0.170.0"), None);
        assert_eq!(version("rust-v0.170.0;cmd"), None);
        assert_eq!(version("rust-v0.170.0-"), None);
    }
}
