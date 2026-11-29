use codex_rpc::CallAdaptation;
use serde_json::{Value, json};

use crate::{model_catalog, project_search, workspace_permissions};

const SOURCE_METHODS: &[&str] = &[
    "fs/readFile",
    "fs/writeFile",
    "fs/readDirectory",
    "fs/getMetadata",
    "fs/createDirectory",
    "process/spawn",
    "process/writeStdin",
    "process/kill",
    "command/exec",
    "config/read",
    "config/batchWrite",
    "configRequirements/read",
    "fuzzyFileSearch",
    "skills/list",
    "app/list",
    "mcpServerStatus/list",
    "account/read",
    "account/rateLimits/read",
    "account/rateLimitResetCredit/consume",
    "plugin/list",
    "plugin/installed",
    "plugin/search",
    "plugin/read",
    "plugin/install",
    "plugin/uninstall",
];

/// Translates source operations to the server attached to this daemon session.
pub(crate) fn adapt_call(method: &str, params: Option<&Value>) -> CallAdaptation {
    match method {
        "opencodex/models/list" => return model_catalog::adapt_call(params),
        "opencodex/project/files/search" => return project_search::search_files(params),
        "opencodex/project/skills/list" => return project_search::list_skills(params),
        "opencodex/config/verifyWorkspacePermissions" => {
            return workspace_permissions::adapt_call(params);
        }
        _ => {}
    }
    let Some(operation) = method.strip_prefix("opencodex/") else {
        return CallAdaptation::PassThrough;
    };
    let Some(native) = SOURCE_METHODS
        .iter()
        .copied()
        .find(|method| *method == operation)
    else {
        return CallAdaptation::PassThrough;
    };
    let mut options = match params {
        Some(Value::Object(options)) => options.clone(),
        None | Some(Value::Null) => {
            return CallAdaptation::Translate {
                method: native,
                params: params.cloned(),
                map_result: None,
            };
        }
        _ => {
            return CallAdaptation::Reject(
                json!({ "code": -32602, "message": "Source params must be an object." }),
            );
        }
    };
    if let Some(directory) = options.remove("workingDirectory") {
        options.insert("cwd".into(), directory);
    }
    if matches!(native, "process/spawn" | "command/exec")
        && let Some(argv) = options.remove("argv")
    {
        options.insert("command".into(), argv);
    }
    CallAdaptation::Translate {
        method: native,
        params: Some(Value::Object(options)),
        map_result: None,
    }
}

/// Projects process and source notifications while retaining output bytes and handles.
pub(crate) fn source_event(method: &str, params: Option<Value>) -> Option<String> {
    let kind = match method {
        "process/outputDelta" => "process.output",
        "process/exited" => "process.exited",
        "command/exec/outputDelta" => "command.output",
        "account/rateLimits/updated" => "account.rateLimitsUpdated",
        "thread/realtime/started" => "realtime.started",
        "thread/realtime/closed" => "realtime.closed",
        "thread/realtime/error" => "realtime.error",
        "thread/realtime/transcript/delta" => "realtime.transcriptDelta",
        "thread/realtime/transcript/done" => "realtime.transcriptDone",
        _ => return None,
    };
    let mut payload = json!({ "kind": kind });
    if let Some(params) = params {
        payload["payload"] = params;
    }
    Some(format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0", "method": "opencodex/source/event", "params": payload
        })
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_source_adapter_should_preserve_process_arguments_and_options() {
        let input = json!({
            "argv": ["git", "status", "--", "path with spaces & Unicode あ"],
            "workingDirectory": "D:\\Work\\Projet", "processHandle": "capture",
            "env": { "PATH": null }, "streamStdin": true, "outputBytesCap": null
        });
        let CallAdaptation::Translate { method, params, .. } =
            adapt_call("opencodex/process/spawn", Some(&input))
        else {
            panic!("expected a process request")
        };

        assert_eq!(method, "process/spawn");
        assert_eq!(
            params,
            Some(json!({
                "command": input["argv"], "cwd": input["workingDirectory"],
                "processHandle": "capture", "env": { "PATH": null },
                "streamStdin": true, "outputBytesCap": null
            }))
        );
    }

    #[test]
    fn test_source_adapter_should_omit_params_for_a_parameterless_request() {
        let CallAdaptation::Translate { method, params, .. } =
            adapt_call("opencodex/account/rateLimits/read", None)
        else {
            panic!("expected a rate limit request");
        };

        assert_eq!(method, "account/rateLimits/read");
        assert_eq!(params, None);
    }

    #[test]
    fn test_source_adapter_should_preserve_process_output_bytes() {
        let payload =
            json!({ "processHandle": "capture", "stream": "stderr", "deltaBase64": "AAH/" });
        let event = source_event("process/outputDelta", Some(payload.clone())).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&event).unwrap(),
            json!({
                "jsonrpc": "2.0", "method": "opencodex/source/event",
                "params": { "kind": "process.output", "payload": payload }
            })
        );
    }
}
