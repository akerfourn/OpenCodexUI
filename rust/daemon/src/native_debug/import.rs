use std::collections::BTreeSet;
use std::io;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_wire::invalid;
use crate::cache_profile;
use crate::native_runtime::Context;
use crate::native_workspace_files;

use super::advanced::{self, COMMON_FIELDS, NODE_LAUNCH_FIELDS};
use super::configuration::{Request, Target, expand, port, text};
use super::preferences;

/// Reads only the explicit workspace launch document through the normal file boundary.
pub(super) fn preview(context: &Context, selected: &Value) -> io::Result<Value> {
    let db = cache_profile::read(&context.cache).map_err(io::Error::other)?;
    preferences::authorize(context, &db, selected)?;
    let mut target = selected.clone();
    target["path"] = json!(".vscode/launch.json");
    let result = native_workspace_files::execute(
        context,
        &json!({"type":"workspaceFiles.read","target":target}),
        "workspaceFiles.read",
    )?;
    if result["ok"] != true {
        return Err(invalid(&format!(
            "Cannot read .vscode/launch.json: {}",
            result["details"].as_str().unwrap_or("Unavailable")
        )));
    }
    let content = result["value"]["content"]
        .as_str()
        .ok_or_else(|| invalid("Invalid launch.json file response."))?;
    parse(content, selected, &Uuid::new_v4().to_string())
}

/// Parses bounded JSON5 input and reports every unsupported field without applying it.
fn parse(content: &str, selected: &Value, id_prefix: &str) -> io::Result<Value> {
    if content.len() > 512 * 1024 {
        return Err(invalid("launch.json exceeds the 512 KiB import limit."));
    }
    let raw: Value = json5::from_str(content).map_err(io::Error::other)?;
    let document = raw
        .as_object()
        .ok_or_else(|| invalid("launch.json must contain a configurations array."))?;
    let configurations = raw["configurations"]
        .as_array()
        .ok_or_else(|| invalid("launch.json must contain a configurations array."))?;
    if configurations.len() > 100 {
        return Err(invalid(
            "At most 100 launch configurations can be previewed.",
        ));
    }
    let issues = document
        .keys()
        .filter(|field| !matches!(field.as_str(), "version" | "configurations"))
        .map(|field| issue("ignored", field))
        .collect::<Vec<_>>();
    let entries = configurations
        .iter()
        .enumerate()
        .map(|(index, raw)| convert(raw, selected, id_prefix, index))
        .collect::<Vec<_>>();
    Ok(json!({"entries":entries,"issues":issues}))
}

/// Applies the current platform override and projects the fields understood by the editor.
fn convert(value: &Value, selected: &Value, id_prefix: &str, index: usize) -> Value {
    let fallback_name = format!("Configuration {}", index + 1);
    let Some(mut raw) = value.as_object().cloned() else {
        return rejected(&fallback_name, "invalid", "configuration");
    };
    let platform = if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    };
    let mut issues = Vec::new();
    if let Some(override_fields) = raw.get(platform).cloned() {
        match override_fields {
            Value::Object(fields) => raw.extend(fields),
            _ => issues.push(issue("invalid", platform)),
        }
    }
    let raw = Value::Object(raw);
    let name = text(&raw["name"]).unwrap_or(&fallback_name);
    let (target, target_name) = match raw["type"].as_str() {
        Some("node" | "pwa-node") => (Target::Node, "node"),
        Some("chrome" | "pwa-chrome") => (Target::Chrome, "chrome"),
        _ => {
            return rejected(
                name,
                "unsupported",
                &format!("type: {}", displayed(raw.get("type"))),
            );
        }
    };
    let Some(request) = Request::parse(&raw["request"]) else {
        return rejected(
            name,
            "unsupported",
            &format!("request: {}", displayed(raw.get("request"))),
        );
    };
    if request == Request::Attach {
        if let Some(field) = ["processId", "browserURL", "websocketAddress"]
            .into_iter()
            .find(|field| raw.get(field).is_some())
        {
            return rejected(name, "unsupported", field);
        }
        if raw.get("address").is_some()
            && !matches!(raw["address"].as_str(), Some("127.0.0.1" | "localhost"))
        {
            return rejected(name, "unsupported", "address (local only)");
        }
    }
    let mut configuration = json!({"id":format!("{id_prefix}:{index}"),"name":name,"context":selected,
        "adapter":"javascript","target":target_name,"request":request.method()});
    let mut consumed = BTreeSet::from(["name", "type", "request", "linux", "windows", "osx"]);
    let workspace = selected["workspacePath"].as_str().unwrap_or_default();
    let mut fields = vec![("cwd", "cwd")];
    if target == Target::Chrome {
        fields.push(("webRoot", "webRoot"));
    }
    if request == Request::Launch {
        fields.push(("runtimeExecutable", "runtime"));
        let (source, argument) = if target == Target::Node {
            ("program", "args")
        } else {
            ("url", "runtimeArgs")
        };
        fields.push((source, source));
        consumed.insert(argument);
        if let Some(args) = arguments(raw.get(argument), argument, workspace, &mut issues) {
            configuration["args"] = args;
        }
    } else {
        consumed.extend(["address", "port"]);
        if target == Target::Chrome {
            fields.push(("urlFilter", "urlFilter"));
        }
        match raw.get("port") {
            None => {
                configuration["port"] = if target == Target::Node {
                    json!(9229)
                } else {
                    json!(9222)
                }
            }
            Some(value) => match port(value) {
                Some(port) => configuration["port"] = json!(port),
                None => issues.push(issue("invalid", "port")),
            },
        }
    }
    for (field, destination) in fields {
        consumed.insert(field);
        if let Some(value) = string(raw.get(field), field, workspace, &mut issues) {
            configuration[destination] = json!(value);
        }
    }
    let mut options = serde_json::Map::new();
    for field in NODE_LAUNCH_FIELDS.iter().chain(COMMON_FIELDS).copied() {
        let Some(value) = raw.get(field).filter(|_| !consumed.contains(field)) else {
            continue;
        };
        if NODE_LAUNCH_FIELDS.contains(&field)
            && (target != Target::Node || request != Request::Launch)
        {
            continue;
        }
        consumed.insert(field);
        match advanced::option(field, value, target, request, workspace) {
            Ok(value) => {
                options.insert(field.into(), value);
            }
            Err(error) if error.to_string().starts_with("Unresolved variable") => {
                issues.push(issue("variable", field))
            }
            Err(_) => issues.push(issue("invalid", field)),
        }
    }
    if !options.is_empty() {
        configuration["advanced"] = Value::Object(options);
    }
    for (field, default) in [
        ("autoAttachChildProcesses", json!(false)),
        ("stopOnEntry", json!(false)),
        ("restart", json!(false)),
        ("console", json!("internalConsole")),
    ] {
        if raw[field] == default {
            consumed.insert(field);
        }
    }
    for field in raw.as_object().unwrap().keys() {
        if !consumed.contains(field.as_str()) {
            issues.push(issue("ignored", field));
        }
    }
    let required = if request == Request::Launch {
        Some(if target == Target::Node {
            "program"
        } else {
            "url"
        })
    } else if target == Target::Chrome {
        Some("urlFilter")
    } else {
        None
    };
    if let Some(field) = required.filter(|field| text(&configuration[field]).is_none()) {
        issues.push(issue("invalid", field));
    }
    json!({"name":name,"configuration":configuration,"issues":issues})
}

/// Imports a string only if all of its substitutions resolve in the workspace.
fn string(
    value: Option<&Value>,
    field: &str,
    workspace: &str,
    issues: &mut Vec<Value>,
) -> Option<String> {
    let Some(value) = value?.as_str() else {
        issues.push(issue("invalid", field));
        return None;
    };
    match expand(value, workspace) {
        Ok(expanded) => Some(expanded),
        Err(unknown) => {
            issues.extend(
                unknown
                    .into_iter()
                    .map(|variable| issue("variable", &format!("{field}: {variable}"))),
            );
            None
        }
    }
}

/// Rejects an incomplete argument vector as a whole after reporting its invalid entries.
fn arguments(
    value: Option<&Value>,
    field: &str,
    workspace: &str,
    issues: &mut Vec<Value>,
) -> Option<Value> {
    let Some(values) = value?.as_array() else {
        issues.push(issue("invalid", field));
        return None;
    };
    let args = values
        .iter()
        .map(|value| string(Some(value), field, workspace, issues))
        .collect::<Vec<_>>();
    args.into_iter()
        .collect::<Option<Vec<_>>>()
        .map(|args| json!(args))
}

/// Keeps unsupported configurations visible in the preview with a concrete reason.
fn rejected(name: &str, kind: &str, field: &str) -> Value {
    json!({"name":name,"configuration":null,"issues":[issue(kind,field)]})
}

/// Records the importer diagnostic used by the normal configuration editor.
fn issue(kind: &str, field: &str) -> Value {
    json!({"kind":kind,"field":field})
}

/// Describes an invalid discriminator without evaluating any input.
fn displayed(value: Option<&Value>) -> String {
    value.map_or_else(
        || "undefined".into(),
        |value| {
            value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_import_should_preview_supported_fields_and_reject_non_local_attachment() {
        let workspace = if cfg!(windows) {
            r"C:\work\repo"
        } else {
            "/work/repo"
        };
        let selection = json!({"sourceId":"source","projectId":"project","workspaceId":"workspace","workspacePath":workspace});
        let content = r#"{ // a workspace file with trailing commas
            configurations: [
                {name:'run',type:'node',request:'launch',program:'${workspaceFolder}${/}index.js',
                 args:['literal','${env:PRIVATE_TOKEN}'],runtimeArgs:['--no-warnings'],preLaunchTask:'unknown'},
                {name:'attach',type:'pwa-node',request:'attach',address:'example.invalid'},
            ],
        }"#;

        let preview = parse(content, &selection, "fixture").unwrap();

        assert_eq!(
            preview["entries"][0]["configuration"]["program"],
            format!("{workspace}{}index.js", std::path::MAIN_SEPARATOR)
        );
        assert_eq!(
            preview["entries"][0]["configuration"]["advanced"]["runtimeArgs"],
            json!(["--no-warnings"])
        );
        assert!(preview["entries"][0]["configuration"].get("args").is_none());
        assert_eq!(
            preview["entries"][0]["issues"],
            json!([
                issue("variable", "args: ${env:PRIVATE_TOKEN}"),
                issue("ignored", "preLaunchTask")
            ])
        );
        assert_eq!(
            preview["entries"][1],
            rejected("attach", "unsupported", "address (local only)")
        );
    }
}
