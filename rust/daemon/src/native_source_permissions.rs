use std::io;
use std::path::Path;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::json_file::JsonFile;
use crate::native_runtime::{Connected, Context, required};
use crate::native_worktree_activity::source_guard;

const FILESYSTEMS: &[&str] = &["read-only", "workspace-write"];
const POLICIES: &[&str] = &["on-request", "untrusted", "never"];
const REVIEWERS: &[&str] = &["user", "auto_review"];

/// Delegates explicit user-default changes to the owning Codex source with revision protection.
pub(crate) fn execute(context: &Context, request: &Value, change: bool) -> io::Result<Value> {
    let id = required(request, "sourceId")?;
    let _source_guard = source_guard(context, id, false)?;
    let source = Source::select(&context.cache, Some(id), &context.settings)?;
    let client = context.connect(Some(id), false, false, false)?;
    let lock = if change {
        let directory = Path::new(required(&context.options, "userDataPath")?);
        let lock = JsonFile::new(directory, "source-permissions.json").open_lock()?;
        lock.lock()?;
        Some(lock)
    } else {
        None
    };
    let mut snapshot = read(&source, &client)?;
    if change {
        let database = crate::cache_profile::read(&context.cache).map_err(io::Error::other)?;
        client.verify_current(&database)?;
        snapshot = update(&source, &client, snapshot, request)?;
    }
    drop(lock);
    snapshot.data["sharedSourceIds"] = json!(shared_sources(context, &source, &snapshot.path)?);
    Ok(snapshot.data)
}

struct Snapshot {
    data: Value,
    path: String,
    version: String,
}

/// Captures configured defaults and requirements without rebinding a running thread.
fn read(source: &Source, client: &Connected<'_>) -> io::Result<Snapshot> {
    let config = client.call("opencodex/config/read", json!({"includeLayers":true}))?;
    let rules = client.call("opencodex/configRequirements/read", json!({}))?;
    let snapshot = describe(
        &source.id,
        &source.settings,
        &config,
        &rules["requirements"],
    )?;
    client.paths.validate(&snapshot.path)?;
    Ok(snapshot)
}

/// Applies only the reviewed edits to the exact base layer, then reads effective defaults again.
fn update(
    source: &Source,
    client: &Connected<'_>,
    snapshot: Snapshot,
    request: &Value,
) -> io::Result<Snapshot> {
    if request["revision"] != snapshot.data["revision"] {
        return Err(invalid(
            "Source permissions changed. Refresh before applying your selections.",
        ));
    }
    let patch = request["patch"]
        .as_object()
        .ok_or_else(|| invalid("Invalid permission selection."))?;
    let edits = permission_edits(&snapshot.data, patch)?;
    let written = client.call("opencodex/config/batchWrite", json!({
        "edits":edits,"expectedVersion":snapshot.version,"filePath":snapshot.path,"reloadUserConfig":false
    }))?;
    if written["status"] != "ok" || written["filePath"] != snapshot.path {
        return Err(io::Error::other(
            "Settings were written but are overridden or their configuration path changed. Refresh to inspect the defaults.",
        ));
    }
    let confirmed = read(source, client)?;
    if confirmed.path != snapshot.path
        || patch
            .iter()
            .any(|(key, value)| confirmed.data[key] != *value)
    {
        return Err(io::Error::other(
            "Codex did not confirm the requested defaults. Refresh the configuration.",
        ));
    }
    Ok(confirmed)
}

/// Finds the writable base user layer using paths in the source filesystem.
pub(crate) fn user_layer(response: &Value) -> io::Result<&Value> {
    response["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|layer| layer["name"]["type"] == "user" && layer["name"]["profile"].is_null())
        .filter(|layer| layer["disabledReason"].is_null())
        .filter(|layer| required(&layer["name"], "file").is_ok() && required(layer, "version").is_ok())
        .ok_or_else(|| invalid("Codex did not expose an editable user configuration. Check the source configuration."))
}

/// Maps configured defaults, inheritance and organization constraints to the existing renderer DTO.
fn describe(
    id: &str,
    settings: &Value,
    response: &Value,
    requirements: &Value,
) -> io::Result<Snapshot> {
    let layer = user_layer(response)?;
    let path = required(&layer["name"], "file")?;
    let version = required(layer, "version")?;
    let config = &response["config"];
    if !config.is_object() {
        return Err(invalid("Codex did not return its source configuration."));
    }
    let profile = config["default_permissions"].as_str();
    let mode = &config["sandbox_mode"];
    let filesystem = match mode.as_str() {
        Some(mode @ ("read-only" | "workspace-write")) => mode,
        _ if !mode.is_null() => "custom",
        _ => match profile {
            Some(":read-only") => "read-only",
            Some(":workspace") => "workspace-write",
            Some(_) => "custom",
            None => "inherited",
        },
    };
    let approval = &config["approval_policy"];
    let policy = match approval.as_str() {
        Some(value) if POLICIES.contains(&value) => value,
        _ if approval.is_null() => "inherited",
        _ => "custom",
    };
    let reviewer = match config["approvals_reviewer"].as_str() {
        Some(value) if REVIEWERS.contains(&value) => value,
        None if config["approvals_reviewer"].is_null() => "inherited",
        _ => return Err(invalid("Codex returned an unsupported approval reviewer.")),
    };
    let network = match filesystem {
        "read-only" => Some(false),
        "workspace-write" if mode == "workspace-write" => Some(
            config["sandbox_workspace_write"]["network_access"]
                .as_bool()
                .unwrap_or(false),
        ),
        "workspace-write" => Some(false),
        _ => None,
    };
    let filesystems = allowed(FILESYSTEMS, &requirements["allowedSandboxModes"]);
    let policies = allowed(POLICIES, &requirements["allowedApprovalPolicies"]);
    let reviewers = allowed(REVIEWERS, &requirements["allowedApprovalsReviewers"]);
    let custom = profile.is_some_and(|profile| !matches!(profile, ":read-only" | ":workspace"));
    let inherited_profile =
        profile.is_some_and(|profile| layer["config"]["default_permissions"] != profile);
    let access_override = custom
        || inherited_profile
        || filesystem == "custom"
        || !requirements["allowedPermissionProfiles"].is_null()
        || !requirements["defaultPermissions"].is_null()
        || overridden(response, "sandbox_mode")
        || overridden(response, "default_permissions");
    // serde_json's default maps serialize keys in order, even when Codex reordered its response.
    let revision_data = json!({"sourceId":id,"response":response,"requirements":requirements,"sourceSettings":settings});
    let revision = format!("{:x}", Sha256::digest(revision_data.to_string().as_bytes()));
    Ok(Snapshot {
        path: path.into(),
        version: version.into(),
        data: json!({
            "sourceId":id,"configPath":path,"profileId":profile,"filesystem":filesystem,
            "approvalPolicy":policy,"approvalsReviewer":reviewer,"networkAccess":network,
            "writableRoots":config["sandbox_workspace_write"]["writable_roots"].as_array().cloned().unwrap_or_default(),
            "allowedFilesystems":filesystems,"allowedPolicies":policies,"allowedReviewers":reviewers,
            "revision":revision,"sharedSourceIds":[],
            "editable":{
                "filesystem":!access_override && !filesystems.is_empty(),
                "networkAccess":!access_override && filesystems.contains(&"workspace-write")
                    && !overridden(response, "sandbox_workspace_write.network_access"),
                "approvalPolicy":!policies.is_empty() && !overridden(response, "approval_policy"),
                "approvalsReviewer":!reviewers.is_empty() && !overridden(response, "approvals_reviewer"),
            }
        }),
    })
}

/// Intersects supported values with an administrator's allowlist when one exists.
fn allowed(supported: &'static [&'static str], constraint: &Value) -> Vec<&'static str> {
    supported
        .iter()
        .copied()
        .filter(|value| {
            constraint.is_null()
                || constraint
                    .as_array()
                    .is_some_and(|options| options.iter().any(|option| option == *value))
        })
        .collect()
}

/// Prevents base-user edits from pretending to replace higher-priority layers.
fn overridden(response: &Value, key: &str) -> bool {
    let root = key.split_once('.').map_or(key, |(root, _)| root);
    let origins = &response["origins"];
    let origin = origins
        .get(key)
        .filter(|origin| !origin.is_null())
        .unwrap_or(&origins[root]);
    match origin["name"]["type"].as_str() {
        Some("user") => !origin["name"]["profile"].is_null(),
        Some("system") => false,
        _ => !origin.is_null(),
    }
}

/// Builds an atomic edit list from a validated, explicit permission selection.
fn permission_edits(
    snapshot: &Value,
    patch: &serde_json::Map<String, Value>,
) -> io::Result<Vec<Value>> {
    if patch.is_empty() {
        return Err(invalid("Select at least one permission to change."));
    }
    let mut edits = Vec::new();
    for (key, value) in patch {
        let (path, choices, unsupported) = match key.as_str() {
            "filesystem" => (
                "sandbox_mode",
                "allowedFilesystems",
                "Unsupported filesystem default.",
            ),
            "approvalPolicy" => (
                "approval_policy",
                "allowedPolicies",
                "Unsupported approval policy.",
            ),
            "approvalsReviewer" => (
                "approvals_reviewer",
                "allowedReviewers",
                "Unsupported approval reviewer.",
            ),
            "networkAccess" => ("sandbox_workspace_write.network_access", "", ""),
            _ => return Err(invalid("Unsupported permission setting.")),
        };
        if snapshot["editable"][key] != true {
            return Err(invalid(
                "This permission is controlled by a custom profile or another configuration layer.",
            ));
        }
        if key == "networkAccess" {
            if !value.is_boolean()
                || patch.get("filesystem").unwrap_or(&snapshot["filesystem"]) != "workspace-write"
            {
                return Err(invalid("Network defaults require workspace-write access."));
            }
            if !snapshot["profileId"].is_null() && !patch.contains_key("filesystem") {
                return Err(invalid(
                    "Select an explicit filesystem default before replacing a built-in permission profile.",
                ));
            }
        } else if !snapshot[choices]
            .as_array()
            .is_some_and(|allowed| allowed.contains(value))
        {
            return Err(invalid(unsupported));
        }
        if key == "filesystem" && !snapshot["profileId"].is_null() {
            // Built-in profiles and the legacy sandbox options are mutually exclusive in Codex.
            edits.push(
                json!({"keyPath":"default_permissions","value":null,"mergeStrategy":"replace"}),
            );
        }
        edits.push(json!({"keyPath":path,"value":value,"mergeStrategy":"upsert"}));
    }
    Ok(edits)
}

/// Compares only already connected sources known to share a filesystem namespace.
fn shared_sources(context: &Context, source: &Source, path: &str) -> io::Result<Vec<String>> {
    let Some(space) = filesystem_space(source) else {
        return Ok(Vec::new());
    };
    let mut peers = Vec::new();
    for candidate in Source::list(&context.cache)? {
        if candidate.id == source.id || filesystem_space(&candidate).as_ref() != Some(&space) {
            continue;
        }
        let Ok(Some(peer)) = context.ready(&candidate.id) else {
            continue;
        };
        let Ok(config) = peer.call("opencodex/config/read", json!({"includeLayers":true})) else {
            continue;
        };
        if user_layer(&config).is_ok_and(|layer| layer["name"]["file"] == path) {
            peers.push(candidate.id);
        }
    }
    Ok(peers)
}

/// Refuses to infer shared configuration from equal text paths on different systems.
fn filesystem_space(source: &Source) -> Option<Value> {
    match source.kind.as_str() {
        "local" => Some(json!(["host"])),
        "custom" if source.settings["hasLocalAccess"] == true => Some(json!(["host"])),
        "wsl" if source.settings["distro"].is_string() => {
            Some(json!(["wsl", source.settings["distro"]]))
        }
        "ssh" if source.settings["user"].is_string() && source.settings["host"].is_string() => {
            Some(json!([
                "ssh",
                source.settings["host"],
                source.settings["port"].as_u64().unwrap_or(22),
                source.settings["user"]
            ]))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_source_permissions_should_preserve_managed_and_custom_filesystem_settings() {
        let response = response(json!({
            "default_permissions":"local-work",
            "sandbox_workspace_write":{"writable_roots":["/private"]},
            "approval_policy":"on-request","approvals_reviewer":"user"
        }));
        let requirements = json!({"allowedSandboxModes":["read-only"],"allowedApprovalsReviewers":["auto_review"]});
        let snapshot = describe("source", &Value::Null, &response, &requirements).unwrap();
        assert_eq!(snapshot.data["filesystem"], "custom");
        assert_eq!(snapshot.data["writableRoots"], json!(["/private"]));
        assert_eq!(snapshot.data["editable"]["filesystem"], false);
        assert_eq!(snapshot.data["editable"]["networkAccess"], false);
        assert_eq!(snapshot.data["allowedFilesystems"], json!(["read-only"]));
        assert_eq!(snapshot.data["allowedReviewers"], json!(["auto_review"]));
        let patch = json!({"filesystem":"workspace-write"});
        assert!(permission_edits(&snapshot.data, patch.as_object().unwrap()).is_err());
    }

    #[test]
    fn test_source_permissions_should_clear_a_builtin_profile_in_the_same_batch_as_its_replacement()
    {
        let response =
            response(json!({"default_permissions":":read-only","approval_policy":"on-request"}));
        let snapshot = describe("source", &Value::Null, &response, &Value::Null).unwrap();
        assert_eq!(snapshot.data["filesystem"], "read-only");
        let patch = json!({"filesystem":"workspace-write","networkAccess":false});
        let edits = permission_edits(&snapshot.data, patch.as_object().unwrap()).unwrap();
        assert_eq!(
            edits,
            [
                json!({"keyPath":"default_permissions","value":null,"mergeStrategy":"replace"}),
                json!({"keyPath":"sandbox_mode","value":"workspace-write","mergeStrategy":"upsert"}),
                json!({"keyPath":"sandbox_workspace_write.network_access","value":false,"mergeStrategy":"upsert"}),
            ]
        );
    }

    #[test]
    fn test_source_permissions_should_identify_overrides_and_changes_to_the_source_revision() {
        let mut response = response(json!({"sandbox_mode":"workspace-write"}));
        response["origins"]["sandbox_workspace_write"] = json!({"name":{"type":"project"}});
        response["origins"]["approval_policy"] = json!({"name":{"type":"user","profile":"work"}});
        let settings = json!({"distro":"one"});
        let before = describe("source", &settings, &response, &Value::Null).unwrap();
        assert_eq!(before.data["editable"]["filesystem"], true);
        assert_eq!(before.data["editable"]["networkAccess"], false);
        assert_eq!(before.data["editable"]["approvalPolicy"], false);
        response["layers"][0]["version"] = json!("version-two");
        let after = describe("source", &settings, &response, &Value::Null).unwrap();
        assert_ne!(before.data["revision"], after.data["revision"]);
    }

    /// Builds an editable base layer without touching a real user configuration.
    fn response(config: Value) -> Value {
        json!({
            "config":config,"origins":{},
            "layers":[{"name":{"type":"user","file":"/test/config.toml","profile":null},
                "config":config,"version":"version-one","disabledReason":null}]
        })
    }
}
