use std::io;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use uuid::Uuid;

use super::journal_entries::{delete_intent, publish, reserve, validate};
use super::remote_move::{administrative_path, inventory, target};
use super::{Target, parse_removed_files, removal_force, require_trust};
use crate::application_wire::invalid;
use crate::native_git_worktrees::Checkout;
use crate::native_runtime::{Connected, Context, required};
use crate::native_worktree_activity::{require_idle, source_guard};
use crate::native_worktree_create_git::{CreationGit, windows_mutation};
use crate::native_worktrees::changed;
use crate::source_files;

/// Captures the linked checkout that may be removed by this operation.
pub(super) struct RemovalProof {
    admin: String,
    head: String,
    receipt: String,
}

/// Shows exactly the files Git will remove from a source-owned managed checkout.
pub(super) fn inspect(context: &Context, db: &Connection, request: &Value) -> io::Result<Value> {
    let client = context.connect(Some(required(request, "sourceId")?), false, false, false)?;
    let t = target(db, request, &CreationGit(Some(&client)), true)?;
    let files = inspect_files(&client, &t)?;
    Ok(
        json!({"projectId":t.project,"workspaceId":t.workspace,"sourceId":t.source,
        "workspacePath":t.path,"totalFileCount":files.len(),"files":files.into_iter().take(100).collect::<Vec<_>>()}),
    )
}

/// Reserves, verifies, and dispatches a reviewed synchronous removal exactly once.
pub(super) fn run(context: &Context, db: &mut Connection, request: &Value) -> io::Result<Value> {
    let source = required(request, "sourceId")?;
    let _guard = source_guard(context, source, true)?;
    let client = context.connect(Some(source), false, false, false)?;
    let t = target(db, request, &CreationGit(Some(&client)), true)?;
    let force = removal_force(request, &t)?;
    let id = reserve(db, &t, None, force)?;
    let proof = match preflight(&client, db, &t, &id, force) {
        Ok(proof) => proof,
        Err(error) => {
            delete_intent(db, &id, false, true)?;
            return Err(error);
        }
    };
    let outcome = dispatch(&client, db, &id, &t, &proof, force, false);
    changed(context, &t.project, source)?;
    outcome.map(|()| Value::Null)
}

/// Checks live usage, detached commit reachability, and local changes before any Git removal.
pub(super) fn preflight(
    client: &Connected<'_>,
    db: &Connection,
    t: &Target,
    id: &str,
    force: bool,
) -> io::Result<RemovalProof> {
    validate(db, t, true)?;
    require_trust(client, &t.checkout)?;
    let compose: bool = db
        .query_row(
            "SELECT compose_used FROM project_workspaces WHERE id=?",
            [&t.workspace],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    let workspace = Some((t.project.as_str(), t.workspace.as_str(), compose));
    crate::native_compose::require_idle(client, &t.path, None, workspace)?;
    require_idle(client, &[t.path.as_str()])?;
    let (entry, admin) = checkout(client, t)?;
    if !force && !files(client, &t.path)?.is_empty() {
        return Err(invalid(
            "Save or remove modified, untracked and ignored files before deleting the workspace.",
        ));
    }
    let receipt = receipt_path(client, t, id)?;
    let directory = client
        .paths
        .parent(&receipt)?
        .ok_or_else(|| invalid("Expected a removal receipt directory."))?;
    source_files::ensure_remote_directory(client, &directory)?;
    CreationGit(Some(client)).prepare_mutation(&t.checkout)?;
    crate::native_compose::require_idle(client, &t.path, None, workspace)?;
    require_idle(client, &[t.path.as_str()])?;
    client.verify_current(db)?;
    Ok(RemovalProof {
        admin,
        head: entry.head,
        receipt,
    })
}

/// Sends the removal once and records completion at the source before replying over the pipe.
pub(super) fn dispatch(
    client: &Connected<'_>,
    db: &mut Connection,
    id: &str,
    t: &Target,
    proof: &RemovalProof,
    force: bool,
    scheduled: bool,
) -> io::Result<()> {
    let rows = db.execute("UPDATE workspace_removals SET state='submitting' WHERE id=?1 AND state='preparing' AND deferred_state IS ?2", params![id,scheduled.then_some("processing")]).map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid("Workspace removal reservation changed."));
    }
    let operation = if client.paths.is_windows(&t.checkout) {
        windows_mutation(
            client,
            db,
            json!({
                "type":"gitWorktree","operation":"remove","attempt":id,"force":force,
                "target":{"checkout":t.checkout,"common":t.common,"path":t.path,"admin":proof.admin,"head":proof.head}
            }),
        )
    } else {
        remove_posix(client, id, t, proof, force)
    };
    let code = operation
        .as_ref()
        .ok()
        .and_then(|value| value["exitCode"].as_i64())
        .and_then(|code| i32::try_from(code).ok());
    db.execute("UPDATE workspace_removals SET state='uncertain',git_exit_code=? WHERE id=? AND state='submitting'", params![code,id]).map_err(io::Error::other)?;
    let result = operation?;
    let outcome = if scheduled && code != Some(0) {
        Ok(())
    } else {
        finish(client, db, id, t, code)
    };
    if let Some(code) = code.filter(|code| *code != 0) {
        let error = result["stderr"].as_str().unwrap_or_default().trim();
        return Err(io::Error::other(format!(
            "Remote Git did not complete removal (exit {code}). {error}"
        )));
    }
    outcome
}

/// Rechecks the frozen identity and writes a receipt in the POSIX source.
fn remove_posix(
    client: &Connected<'_>,
    id: &str,
    t: &Target,
    proof: &RemovalProof,
    force: bool,
) -> io::Result<Value> {
    let script = r#"
set -eu
path=$1 admin=$2 head=$3 receipt=$4 attempt=$5 force=$6
[ ! -e "$receipt" ] && [ ! -L "$receipt" ] || exit 1
[ -d "${receipt%/*}" ] && [ ! -L "${receipt%/*}" ]
[ "$(git -C "$path" rev-parse --absolute-git-dir)" = "$admin" ]
[ "$(git -C "$path" rev-parse --verify HEAD)" = "$head" ]
if ! git -C "$path" symbolic-ref -q HEAD >/dev/null; then
    refs=$(git -C "$path" for-each-ref --contains=HEAD '--format=%(refname)' refs/heads/ refs/tags/)
    [ -n "$refs" ]
fi
if [ "$force" = yes ]; then
    git worktree remove --force -- "$path"
else
    status=$(git -C "$path" --no-optional-locks -c core.fsmonitor=false status --porcelain=v1 --untracked-files=all --ignored=matching --ignore-submodules=none)
    [ -z "$status" ] || exit 1
    git worktree remove -- "$path"
fi
umask 077
set -C
printf '%s\n' "$attempt" > "$receipt"
"#;
    client.process(
        &t.checkout,
        &[
            "sh",
            "-c",
            script,
            "opencodex-remove",
            &t.path,
            &proof.admin,
            &proof.head,
            &proof.receipt,
            id,
            if force { "yes" } else { "no" },
        ],
        28_000,
    )
}

/// Reconciles read-only evidence after interruption, even when the acknowledgement was lost.
pub(super) fn recover(
    context: &Context,
    db: &mut Connection,
    id: &str,
    t: &Target,
    state: &str,
    code: Option<i32>,
) -> io::Result<()> {
    validate(db, t, true)?;
    if state == "preparing" {
        return delete_intent(db, id, false, true);
    }
    let client = context.connect(Some(&t.source), false, false, false)?;
    finish(&client, db, id, t, code)
}

/// Publishes only a proven removal and preserves unresolved results in SQLite.
fn finish(
    client: &Connected<'_>,
    db: &mut Connection,
    id: &str,
    t: &Target,
    code: Option<i32>,
) -> io::Result<()> {
    let git = CreationGit(Some(client));
    let entries = inventory(&git, t)?;
    let registered = entries.iter().any(|entry| git.same(&entry.path, &t.path));
    let missing = git.remote_missing(&t.path)?;
    if missing && !registered {
        if code != Some(0) {
            let receipt = receipt_path(client, t, id)?;
            let directory = client
                .paths
                .parent(&receipt)?
                .ok_or_else(|| invalid("Expected a removal receipt directory."))?;
            source_files::literal_directory(client, &directory)?;
            source_files::require_literal_metadata(
                &source_files::metadata(client, &receipt)?,
                "isFile",
            )?;
            let reply = client.call("opencodex/fs/readFile", json!({"path":receipt}))?;
            if reply["dataBase64"] != STANDARD.encode(format!("{id}\n")) {
                return Err(invalid("Git did not provide the receipt for this removal."));
            }
        }
        client.verify_current(db)?;
        return publish(db, id, t, None);
    }
    if code.is_some_and(|code| code != 0) && !missing && registered && checkout(client, t).is_ok() {
        return delete_intent(db, id, false, false);
    }
    Err(invalid(
        "Git outcome is uncertain; the removal remains reserved for recovery.",
    ))
}

/// Names a source-side receipt without treating database values as directory components.
fn receipt_path(client: &Connected<'_>, t: &Target, id: &str) -> io::Result<String> {
    let token = Uuid::parse_str(id).map_err(|_| invalid("Invalid workspace removal identity."))?;
    Ok(client.paths.join(
        &client.paths.join(&t.common, "opencodexui-removals"),
        &token.to_string(),
    ))
}

/// Inspects files through the owning source and refuses to discard unreachable detached work.
pub(super) fn inspect_files(client: &Connected<'_>, t: &Target) -> io::Result<Vec<Value>> {
    checkout(client, t)?;
    files(client, &t.path)
}

/// Reads the same tracked, untracked and ignored inventory as native local removal.
fn files(client: &Connected<'_>, path: &str) -> io::Result<Vec<Value>> {
    let status = CreationGit(Some(client)).git(
        path,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored=matching",
            "--ignore-submodules=none",
        ],
    )?;
    parse_removed_files(&status)
}

/// Requires a literal, unlocked checkout in the original repository.
fn checkout(client: &Connected<'_>, t: &Target) -> io::Result<(Checkout, String)> {
    let git = CreationGit(Some(client));
    let entry = inventory(&git, t)?
        .into_iter()
        .find(|row| git.same(&row.path, &t.path) && !row.unavailable && row.locked_reason.is_none())
        .ok_or_else(|| invalid("Expected an available, unlocked Git worktree."))?;
    let admin = administrative_path(&git, t, &t.path)?;
    if entry.branch.is_none()
        && git
            .git(
                &t.path,
                &[
                    "for-each-ref",
                    "--contains=HEAD",
                    "--format=%(refname)",
                    "refs/heads/",
                    "refs/tags/",
                ],
            )?
            .trim()
            .is_empty()
    {
        return Err(invalid(
            "Create a branch or tag for the detached commit before removing the worktree.",
        ));
    }
    Ok((entry, admin))
}
