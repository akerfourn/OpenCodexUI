use std::collections::BTreeSet;

use codex_rpc::CallAdaptation;
use serde_json::{Map, Value, json};

const OPTIONAL_NETWORK_FIELDS: &[&str] = &[
    "proxy_url",
    "enable_socks5",
    "transparent_tcp",
    "socks_url",
    "enable_socks5_udp",
    "allow_upstream_proxy",
    "dangerously_allow_non_loopback_proxy",
    "dangerously_allow_all_unix_sockets",
    "mode",
    "domains",
    "unix_sockets",
    "allow_local_binding",
    "mitm",
];

/// Verifies the effective workspace profile using a live read of the attached source's configuration.
pub(crate) fn adapt_call(params: Option<&Value>) -> CallAdaptation {
    let Some(params) = params else {
        return invalid_params();
    };
    let (Some(directory), Some(profile_id), Some(expected)) = (
        params["workingDirectory"]
            .as_str()
            .filter(|path| !path.is_empty()),
        params["profileId"].as_str().filter(|id| !id.is_empty()),
        params["expected"].as_object(),
    ) else {
        return invalid_params();
    };
    let profile_id = profile_id.to_owned();
    let expected = expected.clone();
    CallAdaptation::Translate {
        method: "config/read",
        params: Some(json!({ "cwd": directory })),
        map_result: Some(Box::new(move |response| {
            verify_workspace(&response["config"], &profile_id, &expected)
        })),
    }
}

/// Refuses malformed checks before asking Codex for configuration.
fn invalid_params() -> CallAdaptation {
    CallAdaptation::Reject(json!({
        "code": -32602, "message": "Workspace verification requires a path, profile ID and expected policy."
    }))
}

/// Compares the effective policy and reports mismatched field names without returning their values.
fn verify_workspace(config: &Value, profile_id: &str, expected: &Map<String, Value>) -> Value {
    let loaded_id = config["default_permissions"].as_str();
    let loaded = config["permissions"][profile_id].as_object().cloned();
    let has_profile = loaded.is_some();
    let mut profile = loaded.unwrap_or_default();
    if profile.get("credentials").is_some_and(Value::is_null) {
        profile.remove("credentials");
    }
    if has_profile {
        remove_null_fields(&mut profile, "filesystem", &["glob_scan_max_depth"]);
        remove_null_fields(&mut profile, "network", OPTIONAL_NETWORK_FIELDS);
        if !expected.contains_key("network")
            && profile["network"]
                .as_object()
                .is_some_and(|value| value.is_empty())
        {
            profile.remove("network");
        }
    }
    let differing_fields: Vec<_> = expected
        .keys()
        .chain(profile.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|key| expected.get(*key) != profile.get(*key))
        .collect();
    json!({
        "matches": loaded_id == Some(profile_id) && has_profile && differing_fields.is_empty(),
        "loadedProfileId": loaded_id,
        "differingFields": differing_fields
    })
}

/// Removes only the known unset values supplied by Codex's serializer.
fn remove_null_fields(profile: &mut serde_json::Map<String, Value>, key: &str, fields: &[&str]) {
    let mut value = profile
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    value.retain(|key, value| !(value.is_null() && fields.contains(&key.as_str())));
    profile.insert(key.into(), Value::Object(value));
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_rpc::{ClientFrame, CodexRelay, ReplyAdaptation};
    use std::time::Duration;

    #[test]
    fn test_workspace_checks_should_use_their_own_policy_when_responses_arrive_out_of_order() {
        let mut relay = CodexRelay::new(Duration::from_secs(5));
        let expected =
            json!({ "filesystem": { "/workspace": "write" }, "network": { "enabled": false } });
        let wider =
            json!({ "filesystem": { "/workspace": "write" }, "network": { "enabled": true } });
        for (id, policy) in [("restricted", expected), ("wider", wider)] {
            let call = json!({ "id": id, "method": "opencodex/config/verifyWorkspacePermissions",
                "params": { "workingDirectory": "/workspace", "profileId": "probe", "expected": policy } });
            let Some(ClientFrame::ToServer(frame)) = relay
                .relay_client_frame(
                    &call.to_string(),
                    Duration::ZERO,
                    |_, params| adapt_call(params),
                    |_, _| ReplyAdaptation::PassThrough,
                )
                .unwrap()
            else {
                panic!("expected downstream config read")
            };
            let native: Value = serde_json::from_str(&frame).unwrap();
            assert_eq!(native["method"], "config/read");
            assert_eq!(native["params"], json!({ "cwd": "/workspace" }));
        }
        for (native_id, local_id, verified) in [(2, "wider", false), (1, "restricted", true)] {
            let response = json!({ "id": native_id, "result": { "config": {
                "default_permissions": "probe",
                "permissions": { "probe": {
                    "credentials": null, "filesystem": { "/workspace": "write", "glob_scan_max_depth": null },
                    "network": { "enabled": false, "transparent_tcp": null }
                } }
            } } });
            let frame = relay
                .relay_server_line(&response.to_string(), Duration::ZERO)
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&frame).unwrap(),
                json!({
                    "jsonrpc": "2.0", "id": local_id, "result": {
                        "matches": verified, "loadedProfileId": "probe",
                        "differingFields": if verified { vec![] } else { vec!["network"] }
                    }
                })
            );
        }
    }

    #[test]
    fn test_workspace_check_should_refuse_a_different_profile_or_nonnull_additions() {
        let expected = json!({ "filesystem": {}, "network": { "enabled": false } });
        let mut config =
            json!({ "default_permissions": "other", "permissions": { "probe": expected } });
        let expected = expected.as_object().unwrap();
        assert_eq!(
            verify_workspace(&config, "probe", expected),
            json!({"matches":false,"loadedProfileId":"other","differingFields":[]})
        );
        config["default_permissions"] = json!("probe");
        config["permissions"]["probe"]["network"]["transparent_tcp"] = json!(true);
        assert_eq!(
            verify_workspace(&config, "probe", expected),
            json!({"matches":false,"loadedProfileId":"probe","differingFields":["network"]})
        );
    }
}
