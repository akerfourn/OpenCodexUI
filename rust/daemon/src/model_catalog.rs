use std::collections::HashSet;

use codex_rpc::CallAdaptation;
use serde_json::{Map, Value, json};

/// Lists models in the daemon's engine-independent catalog shape.
pub(crate) fn adapt_call(params: Option<&Value>) -> CallAdaptation {
    let input = match params {
        Some(Value::Object(input)) => input.clone(),
        None => Map::new(),
        _ => {
            return CallAdaptation::Reject(
                json!({ "code": -32602, "message": "Model list params must be an object." }),
            );
        }
    };
    let mut filters = Map::new();
    for (key, value) in input {
        let name = match key.as_str() {
            "pageSize" => "limit",
            "cursor" | "includeHidden" => &key,
            _ => {
                return CallAdaptation::Reject(
                    json!({ "code": -32602, "message": "Unknown model list filter." }),
                );
            }
        };
        filters.insert(name.to_owned(), value);
    }
    CallAdaptation::Translate {
        method: "model/list",
        params: Some(Value::Object(filters)),
        map_result: Some(Box::new(model_page)),
    }
}

/// Converts both current and older reasoning option names and preserves pagination.
fn model_page(response: Value) -> Value {
    let models = response["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(model)
        .collect::<Vec<_>>();
    json!({ "models": models, "nextCursor": nonempty(&response["nextCursor"]) })
}

/// Maps display names, reasoning levels and service tiers for a single model.
fn model(value: &Value) -> Option<Value> {
    let id = nonempty(&value["model"]).or_else(|| nonempty(&value["id"]))?;
    let supported = coalesce(
        &value["supportedReasoningEfforts"],
        &value["supportedReasoningLevels"],
    );
    let default_effort = coalesce(
        &value["defaultReasoningEffort"],
        &value["defaultReasoningLevel"],
    );
    let service_tiers = value["serviceTiers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(service_tier)
        .collect::<Vec<_>>();
    Some(json!({
        "id": id, "model": id, "displayName": nonempty(&value["displayName"]).unwrap_or(id),
        "supportedReasoningEfforts": reasoning_options(supported),
        "defaultReasoningEffort": reasoning_effort(default_effort),
        "serviceTiers": service_tiers,
    }))
}

/// Deduplicates reasoning levels without imposing a fixed set of supported values.
fn reasoning_options(value: &Value) -> Vec<Value> {
    let mut seen = HashSet::new();
    value.as_array().into_iter().flatten().filter_map(|entry| {
        let effort = if entry.is_string() {
            reasoning_effort(entry)
        } else {
            reasoning_effort(coalesce(&entry["reasoningEffort"], &entry["effort"]))
        }?;
        if !seen.insert(effort) {
            return None;
        }
        Some(json!({ "reasoningEffort": effort, "description": entry["description"].as_str().unwrap_or_default() }))
    }).collect()
}

/// Skips unnamed tiers while retaining descriptions and user-visible names.
fn service_tier(value: &Value) -> Option<Value> {
    let id = nonempty(&value["id"])?;
    Some(json!({
        "id": id, "name": nonempty(&value["name"]).unwrap_or(id),
        "description": value["description"].as_str().unwrap_or_default()
    }))
}

/// Matches the blank-string check used by the direct client.
fn reasoning_effort(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| {
        !value
            .trim_matches(|c: char| c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace()))
            .is_empty()
    })
}

/// Nonempty model metadata may intentionally include leading or trailing spaces.
fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.is_empty())
}

/// Falls back to compatibility fields only for missing values.
fn coalesce<'a>(first: &'a Value, second: &'a Value) -> &'a Value {
    if first.is_null() { second } else { first }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_model_catalog_should_keep_future_efforts_and_skip_empty_or_duplicate_rows() {
        let result = model_page(json!({ "nextCursor": "next", "data": [
            { "id": "" },
            { "model": "probe", "defaultReasoningLevel": "future", "supportedReasoningLevels": [
                "future", { "effort": "future" }, "  ", { "effort": "high", "description": "Thorough" }
            ], "serviceTiers": [{ "id": "" }, { "id": "fast" }] }
        ] }));
        assert_eq!(
            result,
            json!({ "nextCursor": "next", "models": [{
            "id": "probe", "model": "probe", "displayName": "probe", "defaultReasoningEffort": "future",
            "supportedReasoningEfforts": [
                { "reasoningEffort": "future", "description": "" },
                { "reasoningEffort": "high", "description": "Thorough" }
            ],
            "serviceTiers": [{ "id": "fast", "name": "fast", "description": "" }]
        }] })
        );
    }
}
