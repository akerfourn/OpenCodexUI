use std::io;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::journal_entries::{delete_intent, publish, reserve, validate};
use super::{Movement, Target, require_trust};
use crate::application_wire::invalid;
use crate::native_git_worktrees::Checkout;
use crate::native_runtime::{Connected, Context, required};
use crate::native_worktree_activity::{require_idle, source_guard};
use crate::native_worktree_create_git::{CreationGit, windows_mutation};
use crate::native_worktrees::{changed, destination_for, find_primary};
use crate::source_files;

/// Journals a secondary checkout move before submitting Git to its source.
pub(super) fn run(context: &Context, db: &mut Connection, request: &Value) -> io::Result<Value> {
    let source = required(request, "sourceId")?;
    let _guard = source_guard(context, source, true)?;
    let client = context.connect(Some(source), false, false, false)?;
    let git = CreationGit(Some(&client));
    let target = target(db, request, &git, false)?;
    require_trust(&client, &target.checkout)?;
    let movement = prepare(context, request, &target, &git)?;
    client.verify_current(db)?;
    let id = reserve(db, &target, Some(&movement), false)?;
    if let Err(error) = preflight(&client, db, &target, &movement) {
        delete_intent(db, &id, true, true)?;
        return Err(error);
    }
    let outcome = dispatch(&client, db, &id, &target, &movement);
    changed(context, &target.project, &target.source)?;
    outcome.map(|()| Value::Null)
}

/// Reconstructs immutable source ownership from the shared catalogue.
pub(super) fn target(
    db: &Connection,
    request: &Value,
    git: &CreationGit<'_, '_>,
    managed: bool,
) -> io::Result<Target> {
    let source = required(request, "sourceId")?;
    let project = required(request, "projectId")?;
    let workspace = required(request, "workspaceId")?;
    let (primary, checkout) = find_primary(db, project, source)?;
    let path: String = db
        .query_row(
            "SELECT path FROM project_workspaces WHERE id=? AND project_id=? AND source_id=?
        AND is_primary=0 AND removed_at IS NULL AND (managed=1 OR ?4=0)",
            params![workspace, project, source, managed],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?
        .ok_or_else(|| invalid("Expected a secondary workspace on this source."))?;
    if request["expectedPath"]
        .as_str()
        .is_some_and(|expected| expected != path)
    {
        return Err(invalid(
            "Workspace path changed. Review it before retrying.",
        ));
    }
    let common = git.repository(&checkout)?;
    Ok(Target {
        workspace: workspace.into(),
        project: project.into(),
        source: source.into(),
        path,
        primary,
        checkout,
        common,
    })
}

/// Freezes the checkout identity and refuses overlapping or already occupied destinations.
fn prepare(
    context: &Context,
    request: &Value,
    t: &Target,
    git: &CreationGit<'_, '_>,
) -> io::Result<Movement> {
    let entries = inventory(git, t)?;
    let entry = entries
        .iter()
        .find(|row| git.same(&row.path, &t.path) && !row.unavailable && row.locked_reason.is_none())
        .ok_or_else(|| invalid("Expected an available, unlocked Git worktree."))?;
    let git_dir = administrative_path(git, t, &t.path)?;
    let (destination, root) = destination_for(
        context,
        request,
        &t.project,
        &t.source,
        &t.workspace,
        git.paths(),
    )?;
    outside_inventory(git, t, &destination, &entries)?;
    git.remote_destination(&t.checkout, &destination, root.as_deref(), &t.project)?;
    Ok(Movement {
        destination,
        root,
        git_dir,
        head: entry.head.clone(),
        branch: entry.branch.clone(),
    })
}

/// Checks live Codex activity and Compose usage while the SQLite reservation is held.
fn preflight(client: &Connected<'_>, db: &Connection, t: &Target, m: &Movement) -> io::Result<()> {
    validate(db, t, false)?;
    let compose: bool = db
        .query_row(
            "SELECT compose_used FROM project_workspaces WHERE id=?",
            [&t.workspace],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    let workspace = Some((t.project.as_str(), t.workspace.as_str(), compose));
    let paths = [t.path.as_str()];
    let git = CreationGit(Some(client));
    crate::native_compose::require_idle(client, &t.path, None, workspace)?;
    require_idle(client, &paths)?;
    let entries = inventory(&git, t)?;
    outside_inventory(&git, t, &m.destination, &entries)?;
    if !matches(&git, t, m, &t.path, &entries)? || !git.remote_missing(&m.destination)? {
        return Err(invalid("Git worktree identity or destination changed."));
    }
    git.prepare_mutation(&t.checkout)?;
    crate::native_compose::require_idle(client, &t.path, None, workspace)?;
    require_idle(client, &paths)?;
    client.verify_current(db)
}

/// Sends one Git move and leaves transport failures durably reserved.
fn dispatch(
    client: &Connected<'_>,
    db: &mut Connection,
    id: &str,
    t: &Target,
    m: &Movement,
) -> io::Result<()> {
    let rows = db
        .execute(
            "UPDATE workspace_moves SET state='submitting' WHERE id=? AND state='preparing'",
            [id],
        )
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid("Workspace move reservation changed."));
    }
    let operation = if client.paths.is_windows(&t.checkout) {
        windows_mutation(
            client,
            db,
            json!({
                "type":"gitWorktree","operation":"move","destination":m.destination,"branch":m.branch,
                "target":{"checkout":t.checkout,"common":t.common,"path":t.path,"admin":m.git_dir,"head":m.head}
            }),
        )
    } else {
        move_posix(client, t, m)
    };
    let code = operation
        .as_ref()
        .ok()
        .and_then(|value| value["exitCode"].as_i64())
        .and_then(|code| i32::try_from(code).ok());
    db.execute("UPDATE workspace_moves SET state='uncertain',git_exit_code=? WHERE id=? AND state='submitting'", params![code,id]).map_err(io::Error::other)?;
    let result = operation?;
    let outcome = finish(client, db, id, t, m, code);
    if let Some(code) = code.filter(|code| *code != 0) {
        let error = result["stderr"].as_str().unwrap_or_default().trim();
        return Err(io::Error::other(format!(
            "Remote Git did not complete the move (exit {code}). {error}"
        )));
    }
    outcome
}

/// Rechecks the frozen identity in the POSIX source before invoking Git.
fn move_posix(client: &Connected<'_>, t: &Target, m: &Movement) -> io::Result<Value> {
    let script = r#"
set -eu
[ ! -e "$2" ] && [ ! -L "$2" ] || exit 1
[ "$(git -C "$1" rev-parse --absolute-git-dir)" = "$3" ]
[ "$(git -C "$1" rev-parse --verify HEAD)" = "$4" ]
[ "$(git -C "$1" symbolic-ref -q HEAD || :)" = "$5" ]
exec git worktree move -- "$1" "$2"
"#;
    client.process(
        &t.checkout,
        &[
            "sh",
            "-c",
            script,
            "opencodex-move",
            &t.path,
            &m.destination,
            &m.git_dir,
            &m.head,
            m.branch.as_deref().unwrap_or(""),
        ],
        28_000,
    )
}

/// Reconciles an interruption using the frozen checkout and administrative directory identities.
pub(super) fn recover(
    context: &Context,
    db: &mut Connection,
    id: &str,
    t: &Target,
    m: &Movement,
    state: &str,
    code: Option<i32>,
) -> io::Result<()> {
    validate(db, t, false)?;
    if state == "preparing" {
        return delete_intent(db, id, true, true);
    }
    let client = context.connect(Some(&t.source), false, false, false)?;
    finish(&client, db, id, t, m, code)
}

/// Publishes only when the old path is absent and Git confirms the same checkout at the destination.
fn finish(
    client: &Connected<'_>,
    db: &mut Connection,
    id: &str,
    t: &Target,
    m: &Movement,
    code: Option<i32>,
) -> io::Result<()> {
    let git = CreationGit(Some(client));
    let entries = inventory(&git, t)?;
    let old_missing = git.remote_missing(&t.path)?;
    client.verify_current(db)?;
    if old_missing
        && !entries.iter().any(|entry| git.same(&entry.path, &t.path))
        && matches(&git, t, m, &m.destination, &entries)?
    {
        return publish(db, id, t, Some(m));
    }
    if code.is_some_and(|code| code != 0)
        && !old_missing
        && git.remote_missing(&m.destination)?
        && !entries
            .iter()
            .any(|entry| git.same(&entry.path, &m.destination))
        && matches(&git, t, m, &t.path, &entries)?
    {
        return delete_intent(db, id, true, false);
    }
    Err(invalid(
        "Git outcome is uncertain; the move remains reserved for recovery.",
    ))
}

/// Reads the registered worktrees of the original shared repository.
pub(super) fn inventory(git: &CreationGit<'_, '_>, t: &Target) -> io::Result<Vec<Checkout>> {
    if !git.same(&git.repository(&t.checkout)?, &t.common) {
        return Err(invalid("Git repository identity changed."));
    }
    let entries = git.inventory(&t.checkout)?;
    if !entries
        .iter()
        .any(|entry| git.same(&entry.path, &t.checkout) && !entry.unavailable)
    {
        return Err(invalid(
            "The primary checkout is no longer registered by Git.",
        ));
    }
    Ok(entries)
}

/// Rejects paths that would overlap a worktree or Git's administrative directory.
fn outside_inventory(
    git: &CreationGit<'_, '_>,
    t: &Target,
    destination: &str,
    entries: &[Checkout],
) -> io::Result<()> {
    let paths = git.paths();
    for path in
        std::iter::once(t.common.as_str()).chain(entries.iter().map(|entry| entry.path.as_str()))
    {
        if paths.contains(path, destination)? || paths.contains(destination, path)? {
            return Err(invalid(
                "Move destination must be separate from existing checkouts and Git metadata.",
            ));
        }
    }
    Ok(())
}

/// Confirms the worktree root and literal Git link within the original common directory.
pub(super) fn administrative_path(
    git: &CreationGit<'_, '_>,
    t: &Target,
    path: &str,
) -> io::Result<String> {
    let client = git.0.ok_or_else(|| invalid("Expected a remote source."))?;
    source_files::literal_directory(client, path)?;
    let root = git.git(path, &["rev-parse", "--show-toplevel"])?;
    let admin = git.git(path, &["rev-parse", "--absolute-git-dir"])?;
    let paths = client.paths;
    let admin = paths.normalize(admin.trim_end_matches(['\r', '\n']))?;
    let registry = paths.join(&t.common, "worktrees");
    if !git.same(root.trim_end_matches(['\r', '\n']), path)
        || !git.same(&git.repository(path)?, &t.common)
        || !paths
            .parent(&admin)?
            .is_some_and(|parent| git.same(&parent, &registry))
    {
        return Err(invalid(
            "Expected a linked worktree of the original repository.",
        ));
    }
    source_files::literal_directory(client, &admin)?;
    Ok(admin)
}

/// Tests exact path, HEAD, branch and the administrative record frozen before dispatch.
fn matches(
    git: &CreationGit<'_, '_>,
    t: &Target,
    m: &Movement,
    path: &str,
    entries: &[Checkout],
) -> io::Result<bool> {
    if !entries.iter().any(|entry| {
        git.same(&entry.path, path)
            && !entry.unavailable
            && entry.locked_reason.is_none()
            && entry.head == m.head
            && entry.branch == m.branch
    }) || git.remote_missing(path)?
    {
        return Ok(false);
    }
    Ok(git.same(&administrative_path(git, t, path)?, &m.git_dir))
}
