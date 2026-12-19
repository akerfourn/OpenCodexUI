use std::collections::BTreeSet;
use std::path::Path;

use serde_json::{Value, json};

use crate::application_catalog::Source;

const DEFAULTS: &str = include_str!("../../../apps/electron-app/src/main/settingsDefaults.json");
const DICTATION_MODELS: &[&str] = &["whisper-tiny", "whisper-base", "whisper-small"];
pub(crate) const DICTATION_LANGUAGES: &[&str] = &[
    "auto", "fr", "en", "de", "es", "it", "pt", "nl", "pl", "ru", "uk", "ar", "hi", "ja", "ko",
    "zh",
];

/// Resolves settings for a profile without starting the compatibility runtime.
pub(crate) fn load(saved: Option<Value>) -> Value {
    let defaults = defaults();
    let Some(saved) = saved.filter(Value::is_object) else {
        return defaults;
    };
    normalize(&defaults, &saved).unwrap_or(defaults)
}

/// Resolves the cached local source identity for settings saved before its UUID was available.
pub(crate) fn resolve_default_source(settings: &mut Value, cache: &Path) {
    if matches!(settings["defaultSourceId"].as_str(), None | Some("default"))
        && let Ok(source) = Source::select(cache, None, settings)
    {
        settings["defaultSourceId"] = json!(source.id);
    }
}

/// Routes preferences that the configured compatibility worker owns in hybrid mode.
pub(crate) fn requires_worker(patch: &Value) -> bool {
    patch.get("workspaceRoots").is_some() || patch.get("logPolicies").is_some()
}

/// Applies a native settings patch while preserving unknown persisted fields.
pub(crate) fn patch(current: &Value, patch: &Value) -> Result<Value, &'static str> {
    let fields = patch
        .as_object()
        .ok_or("Expected a settings patch object.")?;
    for (name, value) in fields {
        match name.as_str() {
            "chatVisualizationsEnabled" if !value.is_boolean() => {
                return Err("Invalid chat visualization preference");
            }
            "folderOpeningMode" if !matches!(value.as_str(), Some("external" | "system")) => {
                return Err("Invalid folder opening mode");
            }
            "fileOpeningMode" if !matches!(value.as_str(), Some("integrated" | "external")) => {
                return Err("Invalid file opening mode");
            }
            _ => {}
        }
    }
    let mut settings = normalize(&defaults(), &merge(current, patch))?;
    if let Some(roots) = fields.get("workspaceRoots") {
        settings["workspaceRoots"] = crate::workspace_root_settings::normalize(roots)?;
    }
    Ok(settings)
}

/// Loads the application defaults shared with the Electron host.
fn defaults() -> Value {
    serde_json::from_str(DEFAULTS).expect("valid embedded settings defaults")
}

/// Retains valid saved fields and restores default values for nested preferences.
fn normalize(defaults: &Value, saved: &Value) -> Result<Value, &'static str> {
    let mut settings = merge(defaults, saved);
    settings["messageRendering"] =
        rendering(&defaults["messageRendering"], &saved["messageRendering"])?;
    settings["chatVisualizationsEnabled"] = json!(saved["chatVisualizationsEnabled"] != false);
    settings["folderOpeningMode"] =
        json!(choice(&saved["folderOpeningMode"], &["system"], "external"));
    settings["fileOpeningMode"] = json!(choice(
        &saved["fileOpeningMode"],
        &["external"],
        "integrated"
    ));
    settings["codexReleaseCheck"] =
        merge(&defaults["codexReleaseCheck"], &saved["codexReleaseCheck"]);
    settings["desktopNotifications"] = merge(
        &defaults["desktopNotifications"],
        &saved["desktopNotifications"],
    );
    settings["dictation"] = dictation(&saved["dictation"]);
    settings["fileLinkGrants"] = grants(&saved["fileLinkGrants"]);
    settings["disabledFileLanguages"] = languages(&saved["disabledFileLanguages"]);
    if settings["developerMode"] != true || settings["performanceMonitoringEnabled"] != true {
        settings["advancedPerformanceMonitoringEnabled"] = json!(false);
    }
    Ok(settings)
}

/// Shallow-merges the supplied fields onto an object.
fn merge(defaults: &Value, saved: &Value) -> Value {
    let mut fields = defaults.as_object().cloned().unwrap_or_default();
    if let Some(saved) = saved.as_object() {
        fields.extend(saved.clone());
    }
    Value::Object(fields)
}

/// Validates the booleans used separately for human and assistant messages.
fn rendering(defaults: &Value, saved: &Value) -> Result<Value, &'static str> {
    let mut rendering = defaults.clone();
    for role in ["user", "assistant"] {
        for field in ["markdown", "math"] {
            if let Some(value) = saved[role].get(field) {
                let enabled = value
                    .as_bool()
                    .ok_or("Invalid message rendering preference")?;
                rendering[role][field] = json!(enabled);
            }
        }
    }
    Ok(rendering)
}

/// Selects a persisted option from the accepted values.
fn choice<'a>(value: &'a Value, accepted: &[&str], fallback: &'a str) -> &'a str {
    value
        .as_str()
        .filter(|option| accepted.contains(option))
        .unwrap_or(fallback)
}

/// Retains only supported dictation preferences.
fn dictation(saved: &Value) -> Value {
    json!({
        "enabled": saved["enabled"] == true,
        "backend": choice(&saved["backend"], &["codex"], "local"),
        "modelId": choice(&saved["modelId"], DICTATION_MODELS, "whisper-base"),
        "language": choice(&saved["language"], DICTATION_LANGUAGES, "auto"),
    })
}

/// Discards malformed saved file grants so they cannot become effective authorizations.
fn grants(saved: &Value) -> Value {
    let keys = [
        "sourceId",
        "projectId",
        "workspaceId",
        "workspacePath",
        "destination",
    ];
    let grants = saved
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|grant| {
            if !matches!(
                grant["access"].as_str(),
                Some("denied" | "readOnly" | "readWrite")
            ) {
                return None;
            }
            let mut fields = serde_json::Map::new();
            for key in keys {
                let value = grant[key].as_str().filter(|text| !text.is_empty())?;
                fields.insert(key.into(), json!(value));
            }
            fields.insert("access".into(), grant["access"].clone());
            Some(Value::Object(fields))
        })
        .collect();
    Value::Array(grants)
}

/// Sorts, deduplicates, and bounds the saved file-language exclusions.
fn languages(saved: &Value) -> Value {
    let unique: BTreeSet<&str> = saved
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| {
            let is_alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
            id.len() <= 80
                && id.bytes().next().is_some_and(is_alphanumeric)
                && id
                    .bytes()
                    .all(|byte| is_alphanumeric(byte) || b"+._-".contains(&byte))
        })
        .collect();
    json!(unique.into_iter().take(1000).collect::<Vec<_>>())
}
