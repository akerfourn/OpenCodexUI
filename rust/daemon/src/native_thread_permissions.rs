use std::io;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::application_wire::invalid;
use crate::native_chat::{native_status, read_thread};
use crate::native_profile::write_connection;
use crate::native_runtime::{Connected, Context, required};
use crate::native_workspace::{Operation, Reservation, Workspace};
use crate::native_worktree_activity::source_guard;
use crate::source_paths::SourcePaths;

struct Snapshot {
    value: Value,
    sandbox: Value,
}

/// Reads or adjusts the policy of one idle source-owned conversation using the existing execution guard.
pub(crate) fn execute(context: &Context, request: &Value, change: bool) -> io::Result<Value> {
    let identity = &request["context"];
    let source = required(identity, "sourceId")?;
    let thread = required(identity, "threadId")?;
    let _source_guard = source_guard(context, source, false)?;
    let mut db = write_connection(&context.cache)?;
    // The short-lived reservation protects configuration from turn start or workspace selection.
    let reservation =
        Reservation::acquire(&mut db, source, None, None, Some(thread), Operation::Turn)?;
    let client = context.connect(Some(source), false, false, false)?;
    reservation.verify_source(&client)?;
    verify_current_thread(&client, thread)?;
    let snapshot = read(&client, &reservation.workspace, thread)?;
    if !change {
        return Ok(snapshot.value);
    }
    if request["revision"] != snapshot.value["revision"] {
        return Err(invalid(
            "Conversation permissions changed. Refresh before applying your selections.",
        ));
    }
    let selection = Selection::parse(thread, &snapshot, &request["patch"])?;
    reservation.verify_source(&client)?;
    client.call("opencodex/thread/settings/update", selection.params.clone())?;
    let confirmed = read(&client, &reservation.workspace, thread)?;
    selection.verify(&snapshot, &confirmed)?;
    Ok(confirmed.value)
}

/// Rejects a busy thread before asking Codex for its authoritative resumed workspace.
fn verify_current_thread(client: &Connected<'_>, thread: &str) -> io::Result<()> {
    match read_thread(client, thread) {
        Ok(response) => {
            let current = &response["thread"];
            if current["id"] != thread {
                return Err(invalid("Codex returned a different conversation."));
            }
            if current["canAcceptDirectInput"] == false
                || !matches!(native_status(current), "idle" | "notLoaded")
            {
                return Err(invalid(
                    "Wait until the conversation is idle before managing its permissions.",
                ));
            }
            Ok(())
        }
        Err(error)
            if error.kind() == io::ErrorKind::InvalidInput
                && error.to_string().to_lowercase().contains("not found") =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Asks Codex for its effective settings without overriding the conversation's workspace or policy.
fn read(client: &Connected<'_>, workspace: &Workspace, thread: &str) -> io::Result<Snapshot> {
    let live = client.call(
        "opencodex/thread/resume",
        json!({"threadId":thread,"excludeTurns":true}),
    )?;
    let config = client.call(
        "opencodex/config/read",
        json!({"workingDirectory":workspace.path}),
    )?;
    if !config["config"].is_object() {
        return Err(invalid("Codex did not return its workspace configuration."));
    }
    describe(
        workspace,
        client.paths,
        thread,
        &live,
        &config["config"]["default_permissions"],
    )
}

/// Includes the full engine policy in the revision even for settings the simplified editor cannot alter.
fn describe(
    workspace: &Workspace,
    paths: SourcePaths,
    thread: &str,
    response: &Value,
    configured_profile: &Value,
) -> io::Result<Snapshot> {
    let live = &response["thread"];
    let cwd = required(response, "cwd")?;
    if live["id"] != thread || !paths.same(&workspace.path, cwd)? {
        return Err(invalid(
            "Codex resumed a different conversation or workspace. Refresh before changing permissions.",
        ));
    }
    if live["canAcceptDirectInput"] == false || native_status(live) != "idle" {
        return Err(invalid(
            "Wait until the conversation is idle before managing its permissions.",
        ));
    }
    let reviewer = response["approvalsReviewer"]
        .as_str()
        .filter(|value| matches!(*value, "user" | "auto_review"))
        .ok_or_else(|| invalid("Codex returned an unsupported approval reviewer."))?;
    let sandbox = &response["sandbox"];
    let filesystem = match sandbox["type"].as_str() {
        Some("readOnly") => "read-only",
        Some("workspaceWrite") => "workspace-write",
        _ => "custom",
    };
    let network = if filesystem == "custom" {
        None
    } else {
        Some(
            sandbox["networkAccess"]
                .as_bool()
                .ok_or_else(|| invalid("Codex did not report effective network permissions."))?,
        )
    };
    let active = &response["activePermissionProfile"];
    let profile = &active["id"];
    let editable = workspace.primary_path.is_none()
        && filesystem != "custom"
        && builtin(profile)
        && builtin(configured_profile);
    let revision_data = json!({"threadId":thread,"sourceId":workspace.source_id,"cwd":cwd,
        "sandbox":sandbox,"activeProfile":active,"configuredProfile":configured_profile,
        "approvalPolicy":response["approvalPolicy"],"approvalsReviewer":reviewer,"canChangeAccess":editable});
    let revision = format!("{:x}", Sha256::digest(revision_data.to_string().as_bytes()));
    let policy = &response["approvalPolicy"];
    let policy = policy
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| policy.to_string());
    Ok(Snapshot {
        value: json!({"threadId":thread,"sourceId":workspace.source_id,"cwd":cwd,
        "profileId":profile,"filesystem":filesystem,"networkAccess":network,"approvalsReviewer":reviewer,
        "approvalPolicy":policy,"canChangeAccess":editable,"revision":revision}),
        sandbox: sandbox.clone(),
    })
}

/// Allows access edits only where a known built-in profile is being used.
fn builtin(profile: &Value) -> bool {
    profile.is_null() || matches!(profile.as_str(), Some(":read-only" | ":workspace"))
}

struct Selection {
    params: Value,
    access_changed: bool,
    filesystem: Value,
    network: Value,
}

impl Selection {
    /// Builds the native override and retains existing writable roots and temporary-directory choices.
    fn parse(thread: &str, snapshot: &Snapshot, patch: &Value) -> io::Result<Self> {
        let reviewer = &patch["approvalsReviewer"];
        let filesystem = patch
            .get("filesystem")
            .unwrap_or(&snapshot.value["filesystem"]);
        let network = patch
            .get("networkAccess")
            .unwrap_or(&snapshot.value["networkAccess"]);
        if !matches!(reviewer.as_str(), Some("user" | "auto_review"))
            || patch.get("filesystem").is_some_and(|_| {
                !matches!(filesystem.as_str(), Some("read-only" | "workspace-write"))
            })
            || patch
                .get("networkAccess")
                .is_some_and(|_| !network.is_boolean())
        {
            return Err(invalid("Unsupported conversation permission selection."));
        }
        let access_changed = *filesystem != snapshot.value["filesystem"]
            || *network != snapshot.value["networkAccess"];
        let mut params = json!({"threadId":thread,"approvalsReviewer":reviewer});
        if access_changed {
            if snapshot.value["canChangeAccess"] != true {
                return Err(invalid(
                    "This workspace uses a protected or custom access profile. Its access cannot be replaced here.",
                ));
            }
            params["sandboxPolicy"] = if filesystem == "read-only" {
                json!({"type":"readOnly","networkAccess":network})
            } else if snapshot.sandbox["type"] == "workspaceWrite" {
                let mut sandbox = snapshot.sandbox.clone();
                sandbox["networkAccess"] = network.clone();
                sandbox
            } else {
                json!({"type":"workspaceWrite","networkAccess":network,"writableRoots":[],
                    "excludeTmpdirEnvVar":true,"excludeSlashTmp":true})
            };
        }
        Ok(Self {
            params,
            access_changed,
            filesystem: filesystem.clone(),
            network: network.clone(),
        })
    }

    /// Requires a fresh Codex snapshot to confirm the requested permissions and preserved policy.
    fn verify(&self, before: &Snapshot, confirmed: &Snapshot) -> io::Result<()> {
        if confirmed.value["approvalsReviewer"] != self.params["approvalsReviewer"]
            || confirmed.value["approvalPolicy"] != before.value["approvalPolicy"]
            || (self.access_changed
                && (confirmed.value["filesystem"] != self.filesystem
                    || confirmed.value["networkAccess"] != self.network
                    || confirmed.sandbox != self.params["sandboxPolicy"]))
            || (!self.access_changed
                && (confirmed.sandbox != before.sandbox
                    || confirmed.value["profileId"] != before.value["profileId"]))
        {
            return Err(invalid(
                "Codex did not confirm the requested permissions. Refresh the effective settings.",
            ));
        }
        Ok(())
    }
}
