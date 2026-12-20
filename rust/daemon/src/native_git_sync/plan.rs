use std::collections::BTreeSet;

use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use super::repository::{Repository, command_failure, commit_id};
use super::{Action, Failure, Plan, Result, Strategy, Target};

/// Resolves exact commit identities and checks whether Git can safely integrate them.
pub(super) fn create(
    repo: &Repository<'_>,
    target: Target,
    strategy: Strategy,
    allow_dirty: bool,
) -> Result<Plan> {
    let initial = repo.require_ready(None, None, allow_dirty)?;
    let branch = initial.status["branchName"].as_str().unwrap();
    let local = repo.head()?;
    let url = repo.push_url(&target, &initial.status)?;
    if target.set_upstream && !has_standard_tracking(repo, &target)? {
        return Err(Failure::new("unsupportedTracking"));
    }
    let remote = repo.remote_head(&url, &target.branch_name)?;
    if let Some(remote) = &remote {
        fetch(repo, &url, &target.branch_name, remote)?;
    }
    repo.require_ready(Some(branch), Some(&local), allow_dirty)?;
    let (ahead, behind) = counts(repo, &local, remote.as_deref())?;
    if let Some(remote) = remote.as_deref().filter(|_| behind > 0) {
        protect_untracked(repo, &local, remote)?;
    }
    let action = match (ahead > 0, behind > 0, strategy) {
        (false, false, _) => Action::None,
        (true, false, _) => Action::Push,
        (false, true, _) => Action::FastForward,
        (true, true, Strategy::Rebase) => Action::Rebase,
        (true, true, Strategy::Merge) => Action::Merge,
    };
    if matches!(action, Action::Merge | Action::Rebase) {
        repo.require_unprotected(branch)?;
    }
    if let Some(remote) = remote.as_deref().filter(|_| action == Action::Rebase) {
        let unpublished =
            repo.text(&["rev-list", "--count", &local, "--not", remote, "--remotes"])?;
        if count(&unpublished)? != ahead {
            return Err(Failure::new("publishedCommits"));
        }
    }
    Ok(Plan {
        target,
        push_url: url,
        branch_name: branch.into(),
        local_head: local,
        remote_head: remote,
        ahead_count: ahead,
        behind_count: behind,
        strategy,
        action,
    })
}

/// Fetches only the reviewed branch into a disposable ref, preserving FETCH_HEAD and tracking refs.
fn fetch(repo: &Repository<'_>, url: &str, branch: &str, expected: &str) -> Result<()> {
    let reference = format!("refs/opencodexui/sync/{}", Uuid::new_v4());
    let refspec = format!("refs/heads/{branch}:{reference}");
    let result = repo
        .checked(&[
            "fetch",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--",
            url,
            &refspec,
        ])
        .and_then(|_| repo.text(&["rev-parse", "--verify", &reference]))
        .and_then(|head| {
            if commit_id(&head)? == expected {
                Ok(())
            } else {
                Err(Failure::new("remoteChanged"))
            }
        });
    let cleanup = repo.checked(&["update-ref", "-d", &reference]);
    result.and(cleanup.map(drop))
}

/// Counts history on each side and refuses integration across unrelated repositories.
fn counts(repo: &Repository<'_>, local: &str, remote: Option<&str>) -> Result<(u64, u64)> {
    let Some(remote) = remote else {
        return Ok((count(&repo.text(&["rev-list", "--count", local])?)?, 0));
    };
    let comparison = format!("{local}...{remote}");
    let counts = repo.text(&["rev-list", "--left-right", "--count", &comparison])?;
    let mut fields = counts.split_whitespace();
    let ahead = count(fields.next().unwrap_or_default())?;
    let behind = count(fields.next().unwrap_or_default())?;
    if fields.next().is_some() {
        return Err(Failure::new("gitFailed"));
    }
    if ahead > 0 && behind > 0 {
        let base = repo.run(&["merge-base", local, remote])?;
        if base.exit_code() == 1 {
            return Err(Failure::new("unrelatedHistories"));
        }
        if !base.success {
            return Err(command_failure("gitFailed", base));
        }
    }
    Ok((ahead, behind))
}

/// Refuses malformed Git counts before constructing a review.
fn count(value: &str) -> Result<u64> {
    value.parse().map_err(|_| Failure::new("gitFailed"))
}

/// Checks new remote paths against ignored and untracked entries before checkout can replace them.
fn protect_untracked(repo: &Repository<'_>, local: &str, remote: &str) -> Result<()> {
    let diff = repo.checked(&[
        "diff",
        "--name-only",
        "--diff-filter=A",
        "-z",
        local,
        remote,
        "--",
    ])?;
    let additions: Vec<_> = diff
        .stdout
        .split('\0')
        .filter(|path| !path.is_empty())
        .collect();
    if additions.is_empty() {
        return Ok(());
    }
    let roots: Vec<_> = additions
        .iter()
        .filter_map(|path| path.split('/').next())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let ignore_case = repo.config("core.ignoreCase", true)?.as_deref() == Some("true");
    let comparable = |path: &str| {
        if ignore_case {
            path.nfc().collect::<String>().to_lowercase()
        } else {
            path.to_owned()
        }
    };
    let incoming: BTreeSet<_> = additions.iter().map(|path| comparable(path)).collect();
    let mut conflicts = BTreeSet::new();
    for roots in roots.chunks(64) {
        let mut args = vec!["--literal-pathspecs", "ls-files", "--others", "-z", "--"];
        args.extend(roots);
        let existing = repo.checked(&args)?;
        for path in existing.stdout.split('\0').filter(|path| !path.is_empty()) {
            if collision(&incoming, &comparable(path)) {
                conflicts.insert(path.to_owned());
            }
        }
    }
    if !conflicts.is_empty() {
        return Err(Failure::with_details(
            "untrackedCollision",
            conflicts.into_iter().collect::<Vec<_>>().join("\n"),
        ));
    }
    Ok(())
}

/// Detects exact, parent and child collisions without comparing every pair of paths.
fn collision(incoming: &BTreeSet<String>, existing: &str) -> bool {
    if incoming.contains(existing)
        || existing
            .match_indices('/')
            .any(|(index, _)| incoming.contains(&existing[..index]))
    {
        return true;
    }
    let prefix = format!("{existing}/");
    incoming
        .range(prefix.clone()..)
        .next()
        .is_some_and(|path| path.starts_with(&prefix))
}

/// Recognizes the standard tracking mapping without modifying custom fetch refspecs.
fn has_standard_tracking(repo: &Repository<'_>, target: &Target) -> Result<bool> {
    let remote = &target.remote_name;
    let key = format!("remote.{remote}.fetch");
    let output = repo.run(&["config", "--get-all", &key])?;
    if output.exit_code() == 1 {
        return Ok(false);
    }
    Ok(output.require_success()?.stdout.trim() == format!("+refs/heads/*:refs/remotes/{remote}/*"))
}

/// Updates the standard tracking ref with Git's compare-and-swap protection.
pub(super) fn update_tracking(repo: &Repository<'_>, plan: &Plan, head: &str) -> Result<()> {
    if !has_standard_tracking(repo, &plan.target)? {
        return tracking_unavailable(plan);
    }
    let reference = format!(
        "refs/remotes/{}/{}",
        plan.target.remote_name, plan.target.branch_name
    );
    let previous = repo.run(&["rev-parse", "--verify", &reference])?;
    let old = if previous.success {
        let old = commit_id(previous.stdout.trim())?;
        if !repo
            .run(&["merge-base", "--is-ancestor", old, head])?
            .success
        {
            return tracking_unavailable(plan);
        }
        old
    } else {
        ""
    };
    let update = repo.run(&["update-ref", "--no-deref", &reference, head, old])?;
    if !update.success {
        return Err(command_failure("trackingSetupFailed", update));
    }
    if plan.target.set_upstream {
        let option = format!("--set-upstream-to={reference}");
        let setup = repo.run(&["branch", &option, "--", &plan.branch_name])?;
        if !setup.success {
            return Err(command_failure("trackingSetupFailed", setup));
        }
    }
    Ok(())
}

/// Signals an incomplete requested upstream even when the exchange itself succeeded.
fn tracking_unavailable(plan: &Plan) -> Result<()> {
    if plan.target.set_upstream {
        return Err(Failure::new("trackingSetupFailed"));
    }
    Ok(())
}
