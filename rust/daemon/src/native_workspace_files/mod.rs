mod ignored;
mod remote;

use std::io;
use std::path::Path;

use opencodex_files::{Access, Failure, FileResult, Grant, LinkAccess};
use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::json_file::JsonFile;
use crate::native_runtime::{Context, required};
use crate::native_tool_context::{CheckoutScope, checkout_in_scope};
use crate::native_worktree_activity::source_guard;

pub(crate) use remote::{
    Helpers, exchange as exchange_with_source, prepare as prepare_source_files,
};

/// Matches the workspace-file entry points implemented by the native backend.
pub(crate) fn supports(method: &str) -> bool {
    opencodex_files::supports(method)
        || matches!(
            method,
            "workspaceFiles.ignored" | "workspaceFiles.setLinkAccess"
        )
}

/// Sends typed success and failure payloads through the existing desktop contracts.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let result = if matches!(method, "images.read" | "chatVisualizations.resolve") {
        read_artifact(context, request, method)
    } else {
        perform(context, request, method)
    };
    Ok(match result {
        Ok(value) => json!({"ok":true,"value":value}),
        Err(error) => json!({"ok":false,"code":error.code,"details":error.details}),
    })
}

/// Uses persisted ownership and grants, excluding a competing move or permission change.
fn perform(context: &Context, request: &Value, method: &str) -> FileResult<Value> {
    let target = &request["target"];
    let checkout_scope = if method == "workspaceFiles.ignored" {
        CheckoutScope::Project
    } else {
        CheckoutScope::WorkspaceFiles
    };
    let scope = WorkspaceScope::new(context, target, checkout_scope)?;
    let _source_guard = source_guard(context, &scope.source.id, false)?;
    scope.verify(context)?;
    if method == "workspaceFiles.ignored" {
        let value = ignored::check(context, &scope, &request["paths"])?;
        scope.verify(context)?;
        return Ok(value);
    }
    let client = scope
        .source
        .is_remote()
        .then(|| context.connect(Some(&scope.source.id), false, false, false))
        .transpose()
        .map_err(source_failure)?;
    let settings = JsonFile::new(
        Path::new(required(&context.options, "userDataPath")?),
        "settings.json",
    );
    let settings_lock = settings.open_lock()?;
    if method == "workspaceFiles.setLinkAccess" || opencodex_files::mutates(method) {
        settings_lock.lock()?;
    } else {
        settings_lock.lock_shared()?;
    }
    let mut saved = settings
        .read_checked()?
        .unwrap_or_else(|| context.settings.clone());
    if !saved.is_object() {
        return Err(Failure::new("unavailable", "Invalid settings document."));
    }
    let grants = read_grants(&saved, target);
    let change_access = method == "workspaceFiles.setLinkAccess";
    let mut operation = request.clone();
    if change_access {
        operation["type"] = json!("workspaceFiles.linkAccess");
    }
    let verify = || scope.verify(context);
    let mut value = if let Some(client) = client {
        remote::execute(
            &context.source_file_helpers,
            &client,
            operation,
            grants,
            verify,
        )?
    } else {
        opencodex_files::execute(&operation, grants, verify)?
    };
    scope.verify(context)?;
    if change_access {
        value = set_link(value, request, &mut saved)?;
        settings.write(&saved)?;
    }
    Ok(value)
}

struct WorkspaceScope {
    root: String,
    source: Source,
    selection: Value,
    checkout_scope: CheckoutScope,
}

impl WorkspaceScope {
    /// Resolves the exact stored workspace in the operation's permitted scope.
    fn new(context: &Context, target: &Value, checkout_scope: CheckoutScope) -> FileResult<Self> {
        let selection = json!({"workspaceId":required(target,"workspaceId")?,
            "projectId":required(target,"projectId")?,"sourceId":required(target,"sourceId")?,
            "projectPath":required(target,"workspacePath")?});
        let (root, source) = checkout_in_scope(context, &selection, checkout_scope)
            .map_err(|error| Failure::new("unavailable", &error.to_string()))?;
        if selection["projectPath"] != root {
            return Err(Failure::new(
                "unavailable",
                "Workspace context changed. Reopen the file from its original workspace.",
            ));
        }
        Ok(Self {
            root,
            source,
            selection,
            checkout_scope,
        })
    }

    /// Revalidates source generation and workspace identity before publishing effects or results.
    fn verify(&self, context: &Context) -> FileResult<()> {
        let (path, owner) = checkout_in_scope(context, &self.selection, self.checkout_scope)
            .map_err(|error| Failure::new("unavailable", &error.to_string()))?;
        if path != self.root
            || owner.id != self.source.id
            || owner.connection_key() != self.source.connection_key()
        {
            return Err(Failure::new(
                "unavailable",
                "The workspace source changed during this file operation.",
            ));
        }
        Ok(())
    }
}

/// Grants apply to the saved source, project, workspace and its reviewed physical path.
fn matches_scope(grant: &Value, target: &Value) -> bool {
    ["sourceId", "projectId", "workspaceId", "workspacePath"]
        .into_iter()
        .all(|field| grant[field] == target[field])
}

/// Loads only persisted grants and ignores all permissions carried by renderer requests.
fn read_grants(settings: &Value, target: &Value) -> Vec<Grant> {
    settings["fileLinkGrants"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|grant| matches_scope(grant, target))
        .filter_map(|grant| serde_json::from_value(grant.clone()).ok())
        .collect()
}

/// Changes exactly one grant after confirming that the reviewed external destination still matches.
fn set_link(inspected: Value, request: &Value, settings: &mut Value) -> FileResult<Value> {
    let access: Access = serde_json::from_value(request["access"].clone())
        .map_err(|_| Failure::new("invalidPath", "Invalid file access mode."))?;
    let mut link: LinkAccess = serde_json::from_value(inspected)
        .map_err(|_| Failure::new("unavailable", "The source did not return link access."))?;
    if !link.external || request["destination"] != link.destination {
        return Err(Failure::new(
            "conflict",
            "Link destination changed. Reopen access settings.",
        ));
    }
    let target = &request["target"];
    let mut grants = settings["fileLinkGrants"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    grants
        .retain(|grant| !matches_scope(grant, target) || grant["destination"] != link.destination);
    grants.push(
        json!({"sourceId":target["sourceId"],"projectId":target["projectId"],
        "workspaceId":target["workspaceId"],"workspacePath":target["workspacePath"],
        "destination":link.destination,"access":access}),
    );
    settings["fileLinkGrants"] = json!(grants);
    link.access = access;
    Ok(json!(link))
}

/// Resolves generated artifacts on the specified source in its own filesystem.
fn read_artifact(context: &Context, request: &Value, method: &str) -> FileResult<Value> {
    let source = Source::select(
        &context.cache,
        Some(required(request, "sourceId")?),
        &context.settings,
    )?;
    let _source_guard = source_guard(context, &source.id, false)?;
    let verify = || {
        let db = crate::cache_profile::read(&context.cache).map_err(source_failure)?;
        source.verify_current(&db).map_err(source_failure)
    };
    let local = source.has_local_access();
    if local && method == "images.read" {
        verify()?;
        return opencodex_files::execute(request, Vec::new(), || Ok(()));
    }
    if !local && !source.is_remote() {
        return Err(Failure::new(
            "unsupported",
            "The source has no native filesystem transport.",
        ));
    }
    let client = context
        .connect(Some(&source.id), false, false, false)
        .map_err(source_failure)?;
    let mut operation = request.clone();
    if method == "chatVisualizations.resolve" {
        operation["codexHome"] = json!(client.codex_home().map_err(source_failure)?);
    }
    let value = if local {
        verify()?;
        opencodex_files::execute(&operation, Vec::new(), || Ok(()))?
    } else {
        remote::execute(
            &context.source_file_helpers,
            &client,
            operation,
            Vec::new(),
            verify,
        )?
    };
    verify()?;
    Ok(value)
}

/// Keeps source connection errors distinct from errors reported by the selected filesystem.
fn source_failure(error: impl std::fmt::Display) -> Failure {
    Failure::new("unavailable", &error.to_string())
}
