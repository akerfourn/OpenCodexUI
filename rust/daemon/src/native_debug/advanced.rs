use std::io;

use serde_json::{Map, Value, json};

use crate::application_wire::invalid;

use super::configuration::{Request, Target, expand, resolve as resolve_path};

const MAX_ENTRIES: usize = 1000;
const MAX_JSON_LENGTH: usize = 128 * 1024;

pub(super) const NODE_LAUNCH_FIELDS: &[&str] = &["env", "envFile", "runtimeArgs", "stopOnEntry"];
pub(super) const COMMON_FIELDS: &[&str] = &[
    "sourceMaps",
    "smartStep",
    "skipFiles",
    "outFiles",
    "resolveSourceMapLocations",
    "sourceMapPathOverrides",
];

/// Validates the stored override objects and resolves allowed substitutions into DAP arguments.
pub(super) fn resolve(
    value: Option<&Value>,
    target: Target,
    request: Request,
    workspace: &str,
) -> io::Result<Map<String, Value>> {
    let Some(value) = value else {
        return Ok(Map::new());
    };
    let fields = value
        .as_object()
        .ok_or_else(|| invalid("Advanced options must be a JSON object."))?;
    let mut options = Map::new();
    for (field, value) in fields {
        options.insert(
            field.clone(),
            option(field, value, target, request, workspace)?,
        );
    }
    if serde_json::to_string(value)?.encode_utf16().count() > MAX_JSON_LENGTH {
        return Err(invalid("Advanced options exceed the 128 KiB limit."));
    }
    Ok(options)
}

/// Applies the same field whitelist to imported and manually authored configurations.
pub(super) fn option(
    field: &str,
    value: &Value,
    target: Target,
    request: Request,
    workspace: &str,
) -> io::Result<Value> {
    if NODE_LAUNCH_FIELDS.contains(&field) && (target != Target::Node || request != Request::Launch)
    {
        return Err(invalid(&format!(
            "Option {field} is only available for Node.js launch configurations."
        )));
    }
    let expand_value = |value: &str| {
        expand(value, workspace)
            .map_err(|_| invalid(&format!("Unresolved variable in advanced option: {field}")))
    };
    match field {
        "sourceMaps" | "smartStep" | "stopOnEntry" => value
            .as_bool()
            .map(Value::Bool)
            .ok_or_else(|| invalid(&format!("Option {field} must be a boolean."))),
        "envFile" => {
            let path = valid_string(value)
                .filter(|path| !path.trim().is_empty())
                .ok_or_else(|| invalid(&format!("Option {field} must be a non-empty string.")))?;
            Ok(json!(resolve_path(workspace, &expand_value(path)?)))
        }
        "runtimeArgs" | "skipFiles" | "outFiles" | "resolveSourceMapLocations" => {
            let argv = value
                .as_array()
                .filter(|array| array.len() <= MAX_ENTRIES)
                .ok_or_else(|| {
                    invalid(&format!(
                        "Option {field} must be an array of strings (at most 1000)."
                    ))
                })?;
            let mut list = Vec::with_capacity(argv.len());
            for value in argv {
                let value = valid_string(value)
                    .filter(|value| field == "runtimeArgs" || !value.trim().is_empty())
                    .ok_or_else(|| {
                        invalid(&format!(
                            "Option {field} must be an array of strings (at most 1000)."
                        ))
                    })?;
                let mut value = expand_value(value)?;
                if field != "runtimeArgs" {
                    value = value.replace('\\', "/");
                }
                list.push(value);
            }
            Ok(json!(list))
        }
        "env" | "sourceMapPathOverrides" => mapping(field, value, expand_value),
        _ => Err(invalid(&format!("Unsupported advanced option: {field}"))),
    }
}

/// Preserves mapping values without including environment contents in validation errors.
fn mapping(
    field: &str,
    value: &Value,
    expand: impl Fn(&str) -> io::Result<String>,
) -> io::Result<Value> {
    let environment = field == "env";
    let entries = value
        .as_object()
        .filter(|entries| entries.len() <= MAX_ENTRIES)
        .ok_or_else(|| invalid(&format!("Invalid mapping: {field}")))?;
    let mut result = Map::new();
    for (key, value) in entries {
        if key.is_empty() || key.contains('\0') || (environment && key.contains('=')) {
            return Err(invalid(&format!("Invalid entry in {field}.")));
        }
        if environment && key.eq_ignore_ascii_case("ELECTRON_RUN_AS_NODE") {
            return Err(invalid("ELECTRON_RUN_AS_NODE is managed by OpenCodexUI."));
        }
        let value = match valid_string(value) {
            Some(value) => json!(expand(value)?),
            None if environment && value.is_null() => Value::Null,
            _ => return Err(invalid(&format!("Invalid entry in {field}."))),
        };
        let key = if environment {
            key.clone()
        } else {
            expand(key)?
        };
        result.insert(key, value);
    }
    Ok(Value::Object(result))
}

/// Rejects process arguments that cannot be represented on the host.
fn valid_string(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.contains('\0'))
}
