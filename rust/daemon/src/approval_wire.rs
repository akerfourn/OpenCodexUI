use std::collections::HashMap;

use codex_rpc::{JsonRpcId, JsonRpcResponse, ReplyAdaptation, ServerEvent};
use serde_json::{Value, json};

const APPROVAL_PREFIX: &str = "opencodex-approval:";

#[derive(Clone, Copy)]
enum ApprovalKind {
    Command,
    FileChange,
    LegacyCommand,
    LegacyFileChange,
    Permissions,
}

struct Approval {
    native_id: JsonRpcId,
    kind: ApprovalKind,
    permissions: Value,
}

/// Stores reverse approval requests by their wire ID for one source connection.
#[derive(Default)]
pub(crate) struct Approvals {
    pending: HashMap<String, Approval>,
    next_id: u64,
}

impl Approvals {
    /// Owns supported approval requests and passes other reverse requests through.
    pub fn adapt_event(&mut self, event: ServerEvent) -> Option<String> {
        match event {
            ServerEvent::Request { id, method, params } => self.open(id, &method, params),
            ServerEvent::Notification { method, params } if method == "serverRequest/resolved" => {
                self.resolved(params?)
            }
            event @ ServerEvent::Notification { .. } => crate::chat_wire::chat_event(event),
            ServerEvent::Response { .. } => None,
        }
    }

    /// Sends a local approval request, retaining the originally requested permission profile.
    fn open(&mut self, id: JsonRpcId, method: &str, params: Option<Value>) -> Option<String> {
        let (kind, wire_kind) = match method {
            "item/commandExecution/requestApproval" => (ApprovalKind::Command, "command"),
            "item/fileChange/requestApproval" => (ApprovalKind::FileChange, "fileChange"),
            "execCommandApproval" => (ApprovalKind::LegacyCommand, "legacyCommand"),
            "applyPatchApproval" => (ApprovalKind::LegacyFileChange, "legacyFileChange"),
            "item/permissions/requestApproval" => (ApprovalKind::Permissions, "permissions"),
            _ => return None,
        };
        let details = params.unwrap_or(Value::Null);
        let permissions = match kind {
            ApprovalKind::Permissions => Value::Object(
                details["permissions"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            ),
            _ => Value::Null,
        };
        self.next_id += 1;
        let handle = format!("{APPROVAL_PREFIX}{}", self.next_id);
        self.pending.insert(
            handle.clone(),
            Approval {
                native_id: id,
                kind,
                permissions,
            },
        );
        Some(format!(
            "{}\n",
            json!({
                "jsonrpc": "2.0", "id": handle, "method": "opencodex/approvals/requested",
                "params": { "kind": wire_kind, "details": details }
            })
        ))
    }

    /// Retires the opaque handle when Codex resolves its own request.
    fn resolved(&mut self, mut params: Value) -> Option<String> {
        let native_id = JsonRpcId::read(params["requestId"].clone()).ok()?;
        let (handle, _) = self
            .pending
            .iter()
            .find(|(_, approval)| approval.native_id == native_id)?;
        let handle = handle.clone();
        self.pending.remove(&handle);
        params["requestId"] = json!(handle);
        Some(format!(
            "{}\n",
            json!({
                "jsonrpc": "2.0", "method": "serverRequest/resolved", "params": params
            })
        ))
    }

    /// Applies a decision once and never forwards local replies to obsolete approvals.
    pub fn adapt_reply(&mut self, id: &JsonRpcId, response: &JsonRpcResponse) -> ReplyAdaptation {
        let JsonRpcId::String(handle) = id else {
            return ReplyAdaptation::PassThrough;
        };
        if !handle.starts_with(APPROVAL_PREFIX) {
            return ReplyAdaptation::PassThrough;
        }
        let Some(approval) = self.pending.remove(handle) else {
            return ReplyAdaptation::Ignore;
        };
        let decision = match response {
            JsonRpcResponse::Success(result) => result.get("opencodexDecision"),
            JsonRpcResponse::Error(_) => {
                return ReplyAdaptation::Respond(approval.native_id, response.clone());
            }
        };
        let native_id = approval.native_id.clone();
        let reply = match decision.filter(|value| valid_decision(value)) {
            Some(decision) => codex_decision(approval, decision),
            None => rejection("Invalid approval decision."),
        };
        ReplyAdaptation::Respond(native_id, reply)
    }
}

/// Encodes modern and legacy decisions and uses only the daemon-owned permission request.
fn codex_decision(approval: Approval, decision: &Value) -> JsonRpcResponse {
    let result = match approval.kind {
        ApprovalKind::Command | ApprovalKind::FileChange => json!({ "decision": decision }),
        ApprovalKind::LegacyCommand | ApprovalKind::LegacyFileChange => json!({
            "decision": match decision.as_str() {
                Some("accept") => "approved",
                Some("acceptForSession") => "approved_for_session",
                Some("cancel") => "abort",
                _ => "denied",
            }
        }),
        ApprovalKind::Permissions => {
            let scope = match decision.as_str() {
                Some("accept") => "turn",
                Some("acceptForSession") => "session",
                _ => return rejection("Permission request declined by the user."),
            };
            json!({ "permissions": approval.permissions, "scope": scope })
        }
    };
    JsonRpcResponse::Success(result)
}

/// Validates supported decision forms before replying to Codex.
pub(crate) fn valid_decision(decision: &Value) -> bool {
    if matches!(
        decision.as_str(),
        Some("accept" | "acceptForSession" | "decline" | "cancel")
    ) {
        return true;
    }
    let Some(fields) = decision.as_object().filter(|fields| fields.len() == 1) else {
        return false;
    };
    if let Some(amendment) = fields.get("acceptWithExecpolicyAmendment") {
        return amendment["execpolicy_amendment"]
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string));
    }
    let amendment = &decision["applyNetworkPolicyAmendment"]["network_policy_amendment"];
    amendment["host"].is_string() && matches!(amendment["action"].as_str(), Some("allow" | "deny"))
}

/// Returns an explicit negative reply for invalid or declined permission requests.
fn rejection(message: &str) -> JsonRpcResponse {
    JsonRpcResponse::Error(json!({ "code": -32000, "message": message }))
}
