use serde_json::{Map, Value, json};

use crate::project_tasks::trim;

/// Decodes the legacy preference contract, including partially written older settings.
pub(crate) fn parse(text: Option<&str>) -> Value {
    let value = text
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .unwrap_or_default();
    normalize(&value)
}

/// Merges only the sections owned by the project preference contract before normalizing them.
pub(crate) fn merge(previous: &Value, patch: &Map<String, Value>) -> Value {
    let mut result = previous.as_object().cloned().unwrap_or_default();
    for (field, value) in patch {
        if matches!(field.as_str(), "git" | "context") {
            if let Some(fields) = value.as_object() {
                let mut merged = previous[field].as_object().cloned().unwrap_or_default();
                merged.extend(fields.clone());
                result.insert(field.clone(), Value::Object(merged));
            }
        } else {
            result.insert(field.clone(), value.clone());
        }
    }
    normalize(&Value::Object(result))
}

/// Encodes empty preferences as SQL NULL so catalogue cleanup retains its existing semantics.
pub(crate) fn serialize(preferences: &Value) -> Option<String> {
    preferences
        .as_object()
        .filter(|fields| !fields.is_empty())
        .map(|_| preferences.to_string())
}

/// Checks the transport representation of a retention override.
pub(crate) fn valid_retention(value: &Value) -> bool {
    value
        .get("days")
        .is_some_and(|days| days.is_null() || retention_days(days).is_some())
}

/// Applies the same persisted defaults to saved JSON and changed preferences.
fn normalize(value: &Value) -> Value {
    let mut result = Map::new();
    if let Some(git) = git(&value["git"]) {
        result.insert("git".into(), git);
    }
    if let Some(context) = context(&value["context"]) {
        result.insert("context".into(), context);
    }
    if let Some(command) = value["workspacePreparation"]
        .get("commandId")
        .and_then(nullable_text)
    {
        result.insert(
            "workspacePreparation".into(),
            json!({ "commandId": command }),
        );
    }
    if let Some(retention) = value.get("workspaceRetention") {
        let days = retention_days(&retention["days"]);
        result.insert("workspaceRetention".into(), json!({ "days": days }));
    }
    Value::Object(result)
}

/// Interprets an exact day count without rounding a fractional retention policy.
fn retention_days(value: &Value) -> Option<u64> {
    value
        .as_f64()
        .filter(|days| days.fract() == 0.0 && (1.0..=3650.0).contains(days))
        .map(|days| days as u64)
}

/// Normalizes the optional Git preferences and drops invalid paths.
fn git(value: &Value) -> Option<Value> {
    let mut git = Map::new();
    if let Some(tag) = value.get("referenceTagName").and_then(nullable_text) {
        git.insert("referenceTagName".into(), json!(tag));
    }
    if let Some(strategy @ ("rebase" | "merge")) = value["syncStrategy"].as_str() {
        git.insert("syncStrategy".into(), json!(strategy));
    }
    let branches = sorted_strings(&value["commitProtectedBranches"], |text| {
        let branch = trim(text);
        (!branch.is_empty()).then(|| branch.to_owned())
    });
    if !branches.is_empty() {
        git.insert("commitProtectedBranches".into(), json!(branches));
    }
    let paths = sorted_strings(&value["deferredPaths"], deferred_path);
    if !paths.is_empty() {
        git.insert("deferredPaths".into(), json!(paths));
    }
    (!git.is_empty()).then_some(Value::Object(git))
}

/// Sorts like JavaScript's default string sort and deduplicates normalized values.
fn sorted_strings(value: &Value, normalize: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut strings: Vec<_> = value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(normalize)
        .collect();
    strings.sort_unstable_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
    strings.dedup();
    strings
}

/// Normalizes a repository-relative staging exclusion.
fn deferred_path(text: &str) -> Option<String> {
    let path = trim(text).replace('\\', "/");
    let relative = path
        .strip_prefix("./")
        .unwrap_or(&path)
        .trim_end_matches('/');
    if relative.is_empty()
        || relative == "."
        || relative.starts_with('/')
        || relative.split('/').any(|segment| segment == "..")
    {
        return None;
    }
    Some(relative.to_owned())
}

/// Normalizes the external context and its optional project-wide access scope.
fn context(value: &Value) -> Option<Value> {
    let profile = value
        .get("permissionsProfileId")
        .and_then(nullable_text)
        .flatten()
        .unwrap_or("opencodex-context");
    let access = value["accessScope"]
        .as_str()
        .filter(|scope| matches!(*scope, "inherit" | "local" | "global"));
    let synced_at = value.get("lastSyncedAt").and_then(nullable_text);
    let folders: Vec<_> = value["folders"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(folder)
        .collect();
    if folders.is_empty()
        && synced_at.is_none()
        && profile == "opencodex-context"
        && access.is_none()
    {
        return None;
    }
    let mut context = json!({ "permissionsProfileId": profile, "folders": folders,
        "lastSyncedAt": synced_at.flatten() });
    if let Some(access) = access {
        context["accessScope"] = json!(access);
    }
    Some(context)
}

/// Preserves the legacy ordering and prevents .env access beyond its folder permission.
fn folder(value: &Value) -> Option<Value> {
    let id = nullable_text(value.get("id")?)??;
    let path = nullable_text(value.get("path")?)??;
    let permission = permission_value(&value["permission"]).unwrap_or("read");
    let mut env = permission_value(&value["envFilePermission"]).unwrap_or("deny");
    if permission == "deny" || (permission == "read" && env == "write") {
        env = "deny";
    }
    Some(json!({
        "id": id, "path": path, "label": value.get("label").and_then(nullable_text).flatten(),
        "enabled": value["enabled"] != false, "permission": permission, "envFilePermission": env,
    }))
}

/// Accepts only the permissions defined by the project context contract.
fn permission_value(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|value| matches!(*value, "deny" | "read" | "write"))
}

/// Distinguishes an invalid value from an explicit null or blank string.
fn nullable_text(value: &Value) -> Option<Option<&str>> {
    if value.is_null() {
        return Some(None);
    }
    value.as_str().map(|value| {
        let text = trim(value);
        (!text.is_empty()).then_some(text)
    })
}
