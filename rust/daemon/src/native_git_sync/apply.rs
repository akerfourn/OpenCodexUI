use serde_json::Value;

use super::plan;
use super::repository::{Repository, command_failure, has_remote};
use super::{
    Action, Failure, Inspection, Operation, OperationKind, Plan, Result, Strategy, conflicts, reply,
};

/// Performs an ordinary push or fast-forward and lets the user review all history integration.
pub(super) fn simple(repo: &Repository<'_>, direction: &str) -> Result<Value> {
    if !matches!(direction, "push" | "pull") {
        return Err(Failure::new("invalidTarget"));
    }
    let target = repo
        .inspect()?
        .suggested_target
        .ok_or_else(|| Failure::new("invalidTarget"))?;
    let allow_dirty = direction == "push";
    let plan = plan::create(repo, target, Strategy::Merge, allow_dirty)?;
    if matches!(plan.action, Action::Merge | Action::Rebase)
        || (allow_dirty && plan.behind_count > 0)
    {
        return Err(Failure::new("advancedRequired"));
    }
    if direction == "pull" && plan.behind_count == 0 {
        return Ok(reply("synchronized", repo.inspect()?));
    }
    reviewed(repo, plan, Some(direction))
}

/// Changes only the selected source's favorite or current branch override.
pub(super) fn configure(repo: &Repository<'_>, request: &Value) -> Result<Value> {
    let inspection = repo.inspect()?;
    if inspection.operation.is_some() {
        return Err(Failure::new("operationInProgress"));
    }
    let branch = &inspection.status["branchName"];
    if request.get("branchName") != Some(branch) {
        return Err(Failure::new("reviewChanged"));
    }
    let (key, remote) = match (request.get("favoriteRemote"), request.get("branchRemote")) {
        (Some(Value::String(remote)), None) => ("remote.pushDefault".into(), Some(remote.as_str())),
        (None, Some(remote @ (Value::Null | Value::String(_)))) => {
            let branch = branch
                .as_str()
                .ok_or_else(|| Failure::new("detachedHead"))?;
            (format!("branch.{branch}.pushRemote"), remote.as_str())
        }
        _ => return Err(Failure::new("invalidTarget")),
    };
    if let Some(remote) = remote {
        if remote.starts_with('-') || !has_remote(&inspection.status, remote) {
            return Err(Failure::new("invalidTarget"));
        }
        repo.checked(&["config", "--local", "--replace-all", &key, remote])?;
    } else {
        let favorite = inspection.status["synchronization"]["favoriteRemote"].as_str();
        if let Some(favorite) = favorite
            && repo.config("remote.pushDefault", false)?.is_none()
        {
            repo.checked(&[
                "config",
                "--local",
                "--replace-all",
                "remote.pushDefault",
                favorite,
            ])?;
        }
        let result = repo.run(&["config", "--local", "--unset-all", &key])?;
        if !matches!(result.exit_code(), 0 | 5) {
            return Err(command_failure("gitFailed", result));
        }
    }
    Ok(reply("inspected", repo.inspect()?))
}

/// Recomputes the reviewed plan, then integrates and transfers only its explicit branch tip.
pub(super) fn reviewed(
    repo: &Repository<'_>,
    reviewed: Plan,
    direction: Option<&str>,
) -> Result<Value> {
    let allow_dirty = direction == Some("push");
    let plan = plan::create(
        repo,
        reviewed.target.clone(),
        reviewed.strategy,
        allow_dirty,
    )?;
    if allow_dirty && plan.behind_count > 0 {
        return Err(Failure::new("advancedRequired"));
    }
    if plan != reviewed {
        return Err(Failure::new("reviewChanged"));
    }
    repo.require_ready(Some(&plan.branch_name), Some(&plan.local_head), allow_dirty)?;
    if let Some(remote) = plan
        .remote_head
        .as_deref()
        .filter(|_| plan.behind_count > 0)
        && let Some(conflicts) = integrate(repo, &plan, remote)?
    {
        return Ok(conflicts);
    }
    let head = check_integrated(repo, &plan, allow_dirty)?;
    let inspection = repo.inspect()?;
    if repo.push_url(&plan.target, &inspection.status)? != plan.push_url {
        return Err(Failure::new("reviewChanged"));
    }
    require_remote_unchanged(repo, &plan)?;
    repo.require_ready(Some(&plan.branch_name), Some(&head), allow_dirty)?;
    if direction != Some("pull")
        && (plan.remote_head.as_deref() != Some(&head) || plan.target.set_upstream)
    {
        push(repo, &plan, &head)?;
    }
    plan::update_tracking(repo, &plan, &head)?;
    Ok(reply("synchronized", repo.inspect()?))
}

/// Integrates the exact remote commit and leaves any conflict in the owning worktree.
fn integrate(repo: &Repository<'_>, plan: &Plan, remote: &str) -> Result<Option<Value>> {
    let args: &[&str] = match plan.action {
        Action::Merge => &["merge", "--no-edit", "--no-ff", remote],
        Action::Rebase => &["rebase", "--rebase-merges", remote],
        _ => &["merge", "--ff-only", remote],
    };
    let integration = repo.run(&editor_free(args))?;
    let inspection = repo.inspect()?;
    if inspection.operation.is_some() {
        return Ok(Some(conflicts(
            inspection,
            command_failure("conflicts", integration).details,
        )));
    }
    integration.require_success()?;
    Ok(None)
}

/// Checks the result of the reviewed integration before considering a remote exchange.
fn check_integrated(repo: &Repository<'_>, plan: &Plan, allow_dirty: bool) -> Result<String> {
    repo.require_ready(Some(&plan.branch_name), None, allow_dirty)?;
    let head = repo.head()?;
    if (plan.behind_count == 0 && head != plan.local_head)
        || (plan.action == Action::FastForward
            && Some(head.as_str()) != plan.remote_head.as_deref())
    {
        return Err(Failure::new("reviewChanged"));
    }
    if plan.action == Action::Merge {
        let parents = repo.text(&["rev-list", "--parents", "-n", "1", &head])?;
        let expected = [
            head.as_str(),
            &plan.local_head,
            plan.remote_head.as_deref().unwrap_or_default(),
        ];
        if !parents.split_whitespace().eq(expected) {
            return Err(Failure::new("reviewChanged"));
        }
    }
    if let Some(remote) = &plan.remote_head
        && !repo
            .run(&["merge-base", "--is-ancestor", remote, &head])?
            .success
    {
        return Err(Failure::new("reviewChanged"));
    }
    Ok(head)
}

/// Detects source changes or a racing destination update without a forced push.
fn require_remote_unchanged(repo: &Repository<'_>, plan: &Plan) -> Result<()> {
    if repo.remote_head(&plan.push_url, &plan.target.branch_name)? != plan.remote_head {
        return Err(Failure::new("remoteChanged"));
    }
    Ok(())
}

/// Pushes one full ref from the reviewed commit and translates Git's concurrent rejection.
fn push(repo: &Repository<'_>, plan: &Plan, head: &str) -> Result<()> {
    let refspec = format!("{head}:refs/heads/{}", plan.target.branch_name);
    let output = repo.run(&[
        "push",
        "--porcelain",
        "--no-follow-tags",
        "--recurse-submodules=no",
        "--",
        &plan.push_url,
        &refspec,
    ])?;
    if !output.success {
        if repo.remote_head(&plan.push_url, &plan.target.branch_name)? != plan.remote_head {
            return Err(command_failure("remoteChanged", output));
        }
        return Err(command_failure("gitFailed", output));
    }
    Ok(())
}

/// Stages exactly one literal path in the still-current, recognized Git conflict.
pub(super) fn resolve(repo: &Repository<'_>, request: &Value) -> Result<Value> {
    let inspection = repo.inspect()?;
    let operation = current_operation(&inspection, &request["operation"])?;
    let path = request["path"]
        .as_str()
        .ok_or_else(|| Failure::new("reviewChanged"))?;
    if !operation.conflicts.iter().any(|conflict| conflict == path) {
        return Err(Failure::new("reviewChanged"));
    }
    repo.checked(&["--literal-pathspecs", "add", "--", path])?;
    Ok(reply("inspected", repo.inspect()?))
}

/// Continues or aborts the identified worktree operation without sending commits.
pub(super) fn recover(repo: &Repository<'_>, request: &Value, abort: bool) -> Result<Value> {
    let inspection = repo.inspect()?;
    let operation = current_operation(&inspection, &request["operation"])?;
    if !abort && !operation.conflicts.is_empty() {
        return Ok(conflicts(inspection, None));
    }
    if !abort && let Some(branch) = &operation.branch_name {
        repo.require_unprotected(branch)?;
    }
    let command = match operation.kind {
        OperationKind::Merge => "merge",
        OperationKind::Rebase => "rebase",
        OperationKind::Other => return Err(Failure::new("unsupportedOperation")),
    };
    let option = if abort { "--abort" } else { "--continue" };
    let result = repo.run(&editor_free(&[command, option]))?;
    let next = repo.inspect()?;
    if next.operation.is_some() {
        return Ok(conflicts(
            next,
            command_failure("conflicts", result).details,
        ));
    }
    result.require_success()?;
    Ok(reply(if abort { "aborted" } else { "continued" }, next))
}

/// Compares only the supplied operation identity, using conflicts freshly read from Git.
fn current_operation<'a>(inspection: &'a Inspection, expected: &Value) -> Result<&'a Operation> {
    let kind = super::input(&expected["kind"], "reviewChanged")?;
    let operation = inspection
        .operation
        .as_ref()
        .filter(|operation| {
            expected["fingerprint"] == operation.fingerprint && operation.kind == kind
        })
        .ok_or_else(|| Failure::new("reviewChanged"))?;
    if operation.kind == OperationKind::Other {
        return Err(Failure::new("unsupportedOperation"));
    }
    Ok(operation)
}

/// Disables editors, auto-stash, and rewrites of other local refs during reviewed integration.
fn editor_free<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut options = vec![
        "-c",
        "core.editor=true",
        "-c",
        "sequence.editor=true",
        "-c",
        "rebase.autoStash=false",
        "-c",
        "rebase.updateRefs=false",
        "-c",
        "merge.autoStash=false",
    ];
    options.extend(args);
    options
}
