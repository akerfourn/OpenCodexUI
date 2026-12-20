use std::io;

use serde_json::Value;

use crate::application_wire::invalid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Policy {
    Disabled,
    Session(usize),
    Retained(u64),
    Unlimited,
}

/// Resolves retention independently for ordinary info and performance records.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Policies {
    pub(super) info: Policy,
    pub(super) performance: Policy,
}

impl Default for Policies {
    fn default() -> Self {
        Self {
            info: Policy::Session(200),
            performance: Policy::Retained(7),
        }
    }
}

impl Policies {
    /// Reads saved policies while retaining the legacy defaults for unset or malformed settings.
    pub fn from_settings(settings: &Value) -> Self {
        settings
            .get("logPolicies")
            .and_then(|value| Self::parse(value).ok())
            .unwrap_or_default()
    }

    /// Rejects unknown fields and excessive retention before saving anything.
    pub fn parse(value: &Value) -> io::Result<Self> {
        shape(value, "logPolicies", &["info", "performanceSlowdown"])?;
        Ok(Self {
            info: parse(&value["info"], "logPolicies.info")?,
            performance: parse(
                &value["performanceSlowdown"],
                "logPolicies.performanceSlowdown",
            )?,
        })
    }

    /// Applies a category rule before the severity default.
    pub(super) fn select(self, severity: &str, category: Option<&str>) -> Policy {
        match (category, severity) {
            (Some("performanceSlowdown"), _) => self.performance,
            (_, "info") => self.info,
            _ => Policy::Unlimited,
        }
    }
}

/// Parses the discriminated policy contract and its mode-specific limit.
fn parse(value: &Value, path: &str) -> io::Result<Policy> {
    if !value.is_object() {
        return Err(invalid(&format!("{path} must be an object.")));
    }
    match value["mode"].as_str() {
        Some("disabled") => {
            shape(value, path, &["mode"])?;
            Ok(Policy::Disabled)
        }
        Some("unlimited") => {
            shape(value, path, &["mode"])?;
            Ok(Policy::Unlimited)
        }
        Some("session") => Ok(Policy::Session(
            limit(value, path, "maxEntries", 10_000)? as usize
        )),
        Some("retained") => Ok(Policy::Retained(limit(
            value,
            path,
            "retentionDays",
            3_650,
        )?)),
        _ => Err(invalid(&format!(
            "{path}.mode must be disabled, session, retained, or unlimited."
        ))),
    }
}

/// Checks exact settings keys so a bound cannot silently be ignored.
fn shape(value: &Value, path: &str, keys: &[&str]) -> io::Result<()> {
    let record = value
        .as_object()
        .ok_or_else(|| invalid(&format!("{path} must be an object.")))?;
    if record.len() != keys.len() || keys.iter().any(|key| !record.contains_key(*key)) {
        return Err(invalid(&format!("{path} has an invalid shape.")));
    }
    Ok(())
}

/// Reads the positive integer accepted by the corresponding policy control.
fn limit(value: &Value, path: &str, key: &str, maximum: u64) -> io::Result<u64> {
    shape(value, path, &["mode", key])?;
    value[key]
        .as_u64()
        .filter(|value| (1..=maximum).contains(value))
        .ok_or_else(|| {
            invalid(&format!(
                "{path}.{key} must be a safe integer between 1 and {maximum}."
            ))
        })
}
