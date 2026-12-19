mod apply;
mod plan;
mod repository;

use std::fs::File;
use std::io;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::native_git_operations::connected_git;
use crate::native_runtime::{Context, required};
use crate::native_tool_context::checkout;
use crate::native_worktree_activity::{git_guard, source_guard};
use repository::Repository;

type Result<T> = std::result::Result<T, Failure>;

struct Failure {
    issue: &'static str,
    details: Option<String>,
}

impl Failure {
    /// Reports a stable issue that the renderer can translate.
    fn new(issue: &'static str) -> Self {
        Self {
            issue,
            details: None,
        }
    }

    /// Adds technical output without making the renderer parse localized Git text.
    fn with_details(issue: &'static str, details: impl Into<String>) -> Self {
        Self {
            issue,
            details: Some(details.into()),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        let issue = if error.kind() == io::ErrorKind::WouldBlock {
            "busy"
        } else {
            "gitFailed"
        };
        Self::with_details(issue, error.to_string())
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Target {
    remote_name: String,
    branch_name: String,
    set_upstream: bool,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Strategy {
    Rebase,
    Merge,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Action {
    None,
    Push,
    FastForward,
    Rebase,
    Merge,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Plan {
    target: Target,
    push_url: String,
    branch_name: String,
    local_head: String,
    remote_head: Option<String>,
    ahead_count: u64,
    behind_count: u64,
    strategy: Strategy,
    action: Action,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum OperationKind {
    Rebase,
    Merge,
    Other,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Operation {
    kind: OperationKind,
    fingerprint: String,
    branch_name: Option<String>,
    conflicts: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Inspection {
    status: Value,
    operation: Option<Operation>,
    suggested_target: Option<Target>,
}

/// Finds all guided and simple synchronization entry points used by the desktop.
pub(crate) fn supports(method: &str) -> bool {
    matches!(
        method,
        "git.sync.inspect"
            | "git.sync.simple"
            | "git.sync.configure"
            | "git.sync.plan"
            | "git.sync.execute"
            | "git.sync.resolve"
            | "git.sync.continue"
            | "git.sync.abort"
    )
}

/// Returns structured outcomes for normal failures and keeps Git effects inside the source guard.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> Value {
    let (repo, _locks) = match scope(context, request) {
        Ok(opened) => opened,
        Err(error) => return failure(None, error),
    };
    match dispatch(&repo, request, method) {
        Ok(response) => response,
        Err(error) => failure(repo.inspect().ok(), error),
    }
}

/// Serializes normal Git operations and alternate names for the same physical Git directory.
fn scope<'a>(context: &'a Context, request: &'a Value) -> Result<(Repository<'a>, Vec<File>)> {
    required(request, "sourceId")?;
    let project = required(request, "projectId")?;
    let (path, owner) = checkout(context, request)?;
    let source_lock = source_guard(context, &owner.id, false)?;
    let worktree_lock = git_guard(context, &owner.id, &path)?;
    let git = connected_git(context, request, path, &owner)?;
    let repo = Repository::open(git, context, project)?;
    let mut locks = vec![source_lock, worktree_lock];
    if repo.directory != repo.git.path {
        locks.push(git_guard(context, &owner.id, &repo.directory)?);
    }
    Ok((repo, locks))
}

/// Dispatches one explicit synchronization phase after the checkout scope has been verified.
fn dispatch(repo: &Repository<'_>, request: &Value, method: &str) -> Result<Value> {
    match method {
        "git.sync.inspect" => Ok(reply("inspected", repo.inspect()?)),
        "git.sync.configure" => apply::configure(repo, request),
        "git.sync.simple" => apply::simple(repo, required(request, "direction")?),
        "git.sync.plan" => {
            let target = input(&request["target"], "invalidTarget")?;
            let strategy = input(&request["strategy"], "invalidTarget")?;
            let inspection = repo.inspect()?;
            let plan = plan::create(repo, target, strategy, false)?;
            let mut response = reply("planned", inspection);
            response["plan"] = json!(plan);
            Ok(response)
        }
        "git.sync.execute" => {
            apply::reviewed(repo, input(&request["plan"], "reviewChanged")?, None)
        }
        "git.sync.resolve" => apply::resolve(repo, request),
        "git.sync.continue" | "git.sync.abort" => {
            apply::recover(repo, request, method == "git.sync.abort")
        }
        _ => Err(Failure::new("invalidTarget")),
    }
}

/// Validates renderer-supplied review fields before using them to build any Git arguments.
fn input<T: serde::de::DeserializeOwned>(value: &Value, issue: &'static str) -> Result<T> {
    serde_json::from_value(value.clone()).map_err(|_| Failure::new(issue))
}

/// Builds the shared desktop response for an inspection or successful phase.
fn reply(outcome: &str, inspection: Inspection) -> Value {
    json!({"outcome":outcome,"inspection":inspection,"plan":null,"issue":null,"details":null})
}

/// Keeps recoverable conflict information available for the source worktree.
fn conflicts(inspection: Inspection, details: Option<String>) -> Value {
    json!({"outcome":"conflicts","inspection":inspection,"plan":null,"issue":"conflicts","details":details})
}

/// Reports structured Git failures with an updated inspection when it is safe to obtain one.
fn failure(inspection: Option<Inspection>, error: Failure) -> Value {
    let outcome = if matches!(error.issue, "gitFailed" | "trackingSetupFailed") {
        "error"
    } else {
        "blocked"
    };
    json!({"outcome":outcome,"inspection":inspection,"plan":null,"issue":error.issue,"details":error.details})
}
