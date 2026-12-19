use std::path::Path;
use std::{fs, io};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
#[path = "native_worktree_actions.rs"]
mod actions;
#[path = "native_workspace_inspection.rs"]
mod inspections;
#[path = "native_worktree_journal.rs"]
mod journal_entries;
#[path = "native_primary_move.rs"]
mod primary_move;
#[path = "native_remote_worktree_move.rs"]
mod remote_move;
#[path = "native_remote_worktree_reattach.rs"]
mod remote_reattach;
#[path = "native_remote_worktree_remove.rs"]
mod remote_remove;
#[path = "native_worktree_removals.rs"]
mod removals;

use journal_entries::{delete_intent, journal, publish, reserve};

use crate::application_wire::invalid;
use crate::native_compose;
use crate::native_git_worktrees::{
    Checkout, administrative_path, git, git_output, inventory, is_checkout_root, lexical_absolute,
    literal_directory, native_path, path_within, repository, same_path,
};
use crate::native_profile::{string, write_connection};
use crate::native_runtime::{Connected, Context, required};
use crate::native_worktree_activity::{require_idle, source_guard};
use crate::native_worktrees::{changed, destination, primary};

struct Target {
    workspace: String,
    project: String,
    source: String,
    path: String,
    primary: String,
    checkout: String,
    common: String,
}

struct Movement {
    destination: String,
    root: Option<String>,
    git_dir: String,
    head: String,
    branch: Option<String>,
}

/// Checks in-flight and unresolved work while allowing an undispatched removal to wait.
pub(crate) fn source_work_pending(database: &Connection, source: &str) -> io::Result<bool> {
    journal_entries::busy(database, source, None)
}

/// Performs source-owned worktree maintenance and reconciles interrupted Git operations.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let mut db = write_connection(&context.cache)?;
    match method {
        "projectWorkspaces.moves.reconcile" => {
            let id = required(request, "moveId")?;
            if primary_move::pending(&db, id)? {
                primary_move::reconcile(context, &mut db, id)
            } else {
                recover(context, &mut db, id, true)
            }
        }
        "projectWorkspaces.removals.reconcile" => {
            recover(context, &mut db, required(request, "removalId")?, false)
        }
        "projectWorkspaces.removals.cancel" | "projectWorkspaces.removals.retry" => {
            removals::update(context, &db, request, method.ends_with(".retry"))
        }
        "projectWorkspaces.lock.read" => actions::lock_state(context, &db, request),
        "projectWorkspaces.lock.update" => {
            actions::lock_update(context, &mut db, &request["input"])
        }
        "projectWorkspaces.relocate" => {
            if remote_source(context, required(request, "sourceId")?)? {
                remote_reattach::run(context, &mut db, request)
            } else {
                actions::relocate(context, &mut db, request)
            }
        }
        "projectWorkspaces.rename" => actions::rename(&db, request),
        "projectWorkspaces.workStatus.update" => actions::work_status(&mut db, &request["input"]),
        "projectWorkspaces.activity" => actions::activity(&db, required(request, "projectId")?),
        "projectWorkspaces.diskUsage.read" => inspections::disk(context, &db, &request["input"]),
        "projectWorkspaces.changes.read" => {
            inspections::changes(context, &mut db, &request["input"])
        }
        "projectWorkspaces.move" => {
            let input = &request["input"];
            if primary_move::requested(&db, input)? {
                primary_move::run(context, &mut db, input)
            } else if crate::application_catalog::Source::select(
                &context.cache,
                Some(required(input, "sourceId")?),
                &context.settings,
            )?
            .is_remote()
            {
                remote_move::run(context, &mut db, input)
            } else {
                run(context, &mut db, input, true)
            }
        }
        "projectWorkspaces.removals.inspect" => {
            if remote_source(context, required(request, "sourceId")?)? {
                return remote_remove::inspect(context, &db, request);
            }
            let target = target(context, &db, request, true)?;
            let files = inspect_files(&target)?;
            Ok(
                json!({"projectId":target.project,"workspaceId":target.workspace,"sourceId":target.source,
                "workspacePath":target.path,"totalFileCount":files.len(),"files":files.into_iter().take(100).collect::<Vec<_>>()}),
            )
        }
        "projectWorkspaces.remove" if request["deferred"] == true => {
            removals::schedule(context, &mut db, request)
        }
        "projectWorkspaces.remove" => {
            if remote_source(context, required(request, "sourceId")?)? {
                remote_remove::run(context, &mut db, request)
            } else {
                run(context, &mut db, request, false)
            }
        }
        _ => Err(invalid("Unsupported worktree maintenance request.")),
    }
}

/// Distinguishes remote operations before any host filesystem inspection.
fn remote_source(context: &Context, source: &str) -> io::Result<bool> {
    Ok(
        crate::application_catalog::Source::select(
            &context.cache,
            Some(source),
            &context.settings,
        )?
        .is_remote(),
    )
}

/// Advances ready, durable removal requests without opening any source.
pub(crate) fn poll(context: &Context) -> io::Result<()> {
    removals::poll(context)
}

/// Resolves current source-owned identities without taking a directory path from the renderer.
fn target(
    context: &Context,
    db: &Connection,
    request: &Value,
    managed: bool,
) -> io::Result<Target> {
    let project = required(request, "projectId")?;
    let source = required(request, "sourceId")?;
    let id = required(request, "workspaceId")?;
    let (primary, checkout) = primary(context, db, project, source)?;
    let path: String = db.query_row("SELECT path FROM project_workspaces WHERE id=? AND project_id=? AND source_id=?
        AND is_primary=0 AND removed_at IS NULL AND (managed=1 OR ?=0)",
        params![id,project,source,managed], |row| row.get(0)).optional().map_err(io::Error::other)?
        .ok_or_else(|| invalid("Only an available secondary workspace with the requested ownership can be maintained."))?;
    if let Some(expected) = string(&request["expectedPath"])
        && expected != path
    {
        return Err(invalid(
            "Workspace path changed. Review it before retrying.",
        ));
    }
    let common = repository(&checkout)?;
    Ok(Target {
        workspace: id.into(),
        project: project.into(),
        source: source.into(),
        path,
        primary,
        checkout,
        common,
    })
}

/// Acquires durable exclusion, repeats preflight, and invokes Git exactly once.
fn run(context: &Context, db: &mut Connection, request: &Value, moving: bool) -> io::Result<Value> {
    let _guard = source_guard(context, required(request, "sourceId")?, true)?;
    let target = target(context, db, request, !moving)?;
    let force = if moving {
        false
    } else {
        removal_force(request, &target)?
    };
    let client = context.connect(Some(&target.source), false, false, false)?;
    require_trust(&client, &target.checkout)?;
    let movement = if moving {
        Some(prepare_move(context, request, &target)?)
    } else {
        None
    };
    let id = reserve(db, &target, movement.as_ref(), force)?;
    if let Err(error) = preflight(&client, db, &target, movement.as_ref(), force) {
        delete_intent(db, &id, moving, true)?;
        return Err(error);
    }
    let outcome = dispatch(db, &id, &target, movement.as_ref(), force, false);
    changed(context, &target.project, &target.source)?;
    outcome.map(|()| Value::Null)
}

/// Checks the same source trust used for immediate or deferred maintenance.
fn require_trust(client: &Connected<'_>, checkout: &str) -> io::Result<()> {
    let config = client.call(
        "opencodex/config/read",
        json!({"workingDirectory":checkout}),
    )?;
    if !client
        .paths
        .trusted(&config["config"]["projects"], checkout)
    {
        return Err(invalid(
            "Trust the primary checkout in Codex before workspace maintenance.",
        ));
    }
    Ok(())
}

/// Binds destructive consent to the reviewed checkout path.
fn removal_force(request: &Value, target: &Target) -> io::Result<bool> {
    let force = request["force"] == true;
    if force && request["expectedPath"].as_str() != Some(&target.path) {
        return Err(invalid(
            "Forced removal requires confirmation of the reviewed workspace path.",
        ));
    }
    Ok(force)
}

/// Dispatches from a held intent and records the result before observing either endpoint.
fn dispatch(
    db: &mut Connection,
    id: &str,
    target: &Target,
    movement: Option<&Movement>,
    force: bool,
    scheduled: bool,
) -> io::Result<()> {
    let moving = movement.is_some();
    let table = journal(moving);
    let constraint = if moving {
        ""
    } else {
        " AND deferred_state IS ?2"
    };
    let statement = format!(
        "UPDATE {table} SET state='submitting' WHERE id=?1 AND state='preparing'{constraint}"
    );
    let state = scheduled.then_some("processing");
    let rows = db
        .execute(
            &statement,
            rusqlite::params_from_iter([Some(id), state].into_iter().take(if moving {
                1
            } else {
                2
            })),
        )
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid("Workspace maintenance reservation changed."));
    }
    let operation = match movement {
        Some(movement) => git_output(
            &target.checkout,
            &[
                "worktree",
                "move",
                "--",
                &target.path,
                &movement.destination,
            ],
        ),
        None if force => git_output(
            &target.checkout,
            &["worktree", "remove", "--force", "--", &target.path],
        ),
        None => git_output(
            &target.checkout,
            &["worktree", "remove", "--", &target.path],
        ),
    };
    let code = operation
        .as_ref()
        .ok()
        .and_then(|output| output.status.code());
    db.execute(
        &format!(
            "UPDATE {table} SET state='uncertain',git_exit_code=? WHERE id=? AND state='submitting'"
        ),
        params![code, id],
    )
    .map_err(io::Error::other)?;
    let outcome = if scheduled && code != Some(0) {
        Ok(())
    } else {
        finish(db, id, target, movement, code)
    };
    let output = operation?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    outcome
}

/// Captures the same commit, branch and administrative Git directory across a move.
fn prepare_move(context: &Context, request: &Value, target: &Target) -> io::Result<Movement> {
    let entry = available(target)?;
    let git_dir = administrative_path(&target.path)?;
    if same_path(&git_dir, &target.common) {
        return Err(invalid(
            "Git cannot move the repository's main checkout as a worktree.",
        ));
    }
    let (location, root) = move_destination(
        context,
        request,
        &target.project,
        &target.source,
        &target.workspace,
        &target.path,
    )?;
    for existing in [&target.checkout, &target.path] {
        if same_path(&location, existing)
            || path_within(&location, existing)
            || path_within(existing, &location)
        {
            return Err(invalid(
                "Move destination must be separate from both existing checkouts.",
            ));
        }
    }
    if !missing(&location)? || !outside_inventory(target, &location)? {
        return Err(invalid(
            "A directory or Git checkout already owns the destination.",
        ));
    }
    Ok(Movement {
        destination: location,
        root,
        git_dir,
        head: entry.head,
        branch: entry.branch,
    })
}

/// Resolves an absent leaf under a verified local destination parent shared by both move modes.
fn move_destination(
    context: &Context,
    request: &Value,
    project: &str,
    source: &str,
    workspace: &str,
    from: &str,
) -> io::Result<(String, Option<String>)> {
    let (location, root) = destination(context, request, project, source, workspace)?;
    if same_path(&location, from) || path_within(&location, from) || path_within(from, &location) {
        return Err(invalid(
            "Move destination must be separate from the current checkout.",
        ));
    }
    if let Some(root) = &root {
        literal_directory(Path::new(root))?;
        match fs::create_dir(Path::new(root).join(project)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let requested = Path::new(&location);
    let parent = requested
        .parent()
        .ok_or_else(|| invalid("Expected a destination parent."))?;
    literal_directory(parent)?;
    let leaf = requested
        .file_name()
        .ok_or_else(|| invalid("Expected a destination name."))?;
    Ok((
        lexical_absolute(&Path::new(&native_path(parent)?).join(leaf))?,
        root,
    ))
}

/// Prevents changes while Codex, a terminal, or a retained Compose stack may be using the checkout.
fn preflight(
    client: &Connected<'_>,
    db: &Connection,
    t: &Target,
    movement: Option<&Movement>,
    force: bool,
) -> io::Result<()> {
    journal_entries::validate(db, t, movement.is_none())?;
    let compose = db
        .query_row(
            "SELECT compose_used FROM project_workspaces WHERE id=?",
            [&t.workspace],
            |row| row.get::<_, bool>(0),
        )
        .map_err(io::Error::other)?;
    literal_directory(Path::new(&t.path))?;
    let paths = [t.path.as_str()];
    let workspace = Some((t.project.as_str(), t.workspace.as_str(), compose));
    native_compose::require_idle(client, &t.path, None, workspace)?;
    require_idle(client, &paths)?;
    if let Some(movement) = movement {
        if !matches(t, movement, &t.path)?
            || !missing(&movement.destination)?
            || !outside_inventory(t, &movement.destination)?
        {
            return Err(invalid("Git worktree identity or destination changed."));
        }
    } else if !inspect_files(t)?.is_empty() && !force {
        return Err(invalid(
            "Save or remove modified, untracked and ignored files before deleting the workspace.",
        ));
    }
    native_compose::require_idle(client, &t.path, None, workspace)?;
    require_idle(client, &paths)
}

/// Loads a frozen operation and reconciles it using only filesystem and Git observations.
fn recover(context: &Context, db: &mut Connection, id: &str, moving: bool) -> io::Result<Value> {
    let extra = if moving {
        ", destination_path,root_path,git_directory,expected_head,expected_branch,primary_snapshot"
    } else {
        ",NULL,NULL,NULL,NULL,NULL,NULL"
    };
    let (target, state, code, incompatible, movement) = db
        .query_row(
            &format!(
                "SELECT workspace_id,project_id,source_id,
        workspace_path,primary_workspace_id,project_path,repository_path,state,git_exit_code{extra}
        FROM {} WHERE id=?",
                journal(moving)
            ),
            [id],
            |row| {
                let location: Option<String> = row.get(9)?;
                let movement = location
                    .map(|destination| -> rusqlite::Result<Movement> {
                        Ok(Movement {
                            destination,
                            root: row.get(10)?,
                            git_dir: row.get(11)?,
                            head: row.get(12)?,
                            branch: row.get(13)?,
                        })
                    })
                    .transpose()?;
                Ok((
                    Target {
                        workspace: row.get(0)?,
                        project: row.get(1)?,
                        source: row.get(2)?,
                        path: row.get(3)?,
                        primary: row.get(4)?,
                        checkout: row.get(5)?,
                        common: row.get(6)?,
                    },
                    row.get::<_, String>(7)?,
                    row.get::<_, Option<i32>>(8)?,
                    row.get::<_, Option<String>>(14)?,
                    movement,
                ))
            },
        )
        .map_err(io::Error::other)?;
    let _guard = source_guard(context, &target.source, true)?;
    if incompatible.is_some() {
        return Err(invalid(
            "This pending operation requires compatibility recovery.",
        ));
    }
    let owner = crate::application_catalog::Source::select(
        &context.cache,
        Some(&target.source),
        &context.settings,
    )?;
    if moving && owner.is_remote() {
        let movement = movement
            .as_ref()
            .ok_or_else(|| invalid("Expected a reserved movement."))?;
        remote_move::recover(context, db, id, &target, movement, &state, code)?;
        changed(context, &target.project, &target.source)?;
        return Ok(Value::Null);
    }
    if owner.is_remote() {
        remote_remove::recover(context, db, id, &target, &state, code)?;
        changed(context, &target.project, &target.source)?;
        return Ok(Value::Null);
    }
    primary(context, db, &target.project, &target.source)?;
    if state == "preparing" {
        delete_intent(db, id, moving, true)?;
        changed(context, &target.project, &target.source)?;
        return Ok(Value::Null);
    }
    finish(db, id, &target, movement.as_ref(), code)?;
    changed(context, &target.project, &target.source)?;
    Ok(Value::Null)
}

/// Publishes only a proven outcome and never repeats a physical Git operation.
fn finish(
    db: &mut Connection,
    id: &str,
    t: &Target,
    movement: Option<&Movement>,
    code: Option<i32>,
) -> io::Result<()> {
    let entries = entries(t)?;
    let old_missing = missing(&t.path)?;
    let registered = entries.iter().any(|entry| same_path(&entry.path, &t.path));
    if let Some(m) = movement {
        if old_missing && !registered && matches(t, m, &m.destination)? {
            return publish(db, id, t, Some(m));
        }
        if code.is_some_and(|code| code != 0)
            && !old_missing
            && missing(&m.destination)?
            && !entries
                .iter()
                .any(|entry| same_path(&entry.path, &m.destination))
            && matches(t, m, &t.path)?
        {
            return delete_intent(db, id, true, false);
        }
    } else {
        if old_missing && !registered {
            return publish(db, id, t, None);
        }
        if code.is_some_and(|code| code != 0) && !old_missing && registered && available(t).is_ok()
        {
            return delete_intent(db, id, false, false);
        }
    }
    Err(invalid(
        "Git outcome is uncertain; the journal remains reserved for recovery.",
    ))
}

/// Reads only the inventory of the original shared repository.
fn entries(t: &Target) -> io::Result<Vec<Checkout>> {
    if !same_path(&repository(&t.checkout)?, &t.common) {
        return Err(invalid("Git repository identity changed."));
    }
    let entries = inventory(&t.checkout)?;
    if !entries
        .iter()
        .any(|entry| same_path(&entry.path, &t.checkout) && !entry.unavailable)
    {
        return Err(invalid(
            "The primary checkout is no longer registered by Git.",
        ));
    }
    Ok(entries)
}

/// Requires the original checkout to be unlocked and attached to its original repository.
fn available(t: &Target) -> io::Result<Checkout> {
    let entry = entries(t)?
        .into_iter()
        .find(|entry| {
            same_path(&entry.path, &t.path) && !entry.unavailable && entry.locked_reason.is_none()
        })
        .ok_or_else(|| invalid("Expected an available, unlocked Git worktree."))?;
    if !same_path(&repository(&t.path)?, &t.common) || !is_checkout_root(&t.path)? {
        return Err(invalid("Worktree repository identity changed."));
    }
    Ok(entry)
}

/// Checks the exact Git checkout and administrative record at a candidate move path.
fn matches(t: &Target, m: &Movement, path: &str) -> io::Result<bool> {
    if missing(path)? {
        return Ok(false);
    }
    Ok(entries(t)?.iter().any(|entry| {
        same_path(&entry.path, path)
            && !entry.unavailable
            && entry.locked_reason.is_none()
            && entry.head == m.head
            && entry.branch == m.branch
    }) && same_path(&repository(path)?, &t.common)
        && same_path(&administrative_path(path)?, &m.git_dir)
        && is_checkout_root(path)?)
}

/// Keeps the destination separate from every checkout and the common Git directory.
fn outside_inventory(t: &Target, destination: &str) -> io::Result<bool> {
    let overlaps = |path: &str| {
        same_path(path, destination)
            || path_within(path, destination)
            || path_within(destination, path)
    };
    Ok(!overlaps(&t.common) && !entries(t)?.iter().any(|entry| overlaps(&entry.path)))
}

/// Requires a literal reachable parent before interpreting directory absence.
fn missing(path: &str) -> io::Result<bool> {
    crate::native_directory::missing(Path::new(path))
}

/// Protects unreachable detached work and reads the complete tracked, ignored and untracked inventory.
fn inspect_files(t: &Target) -> io::Result<Vec<Value>> {
    let entry = available(t)?;
    if entry.branch.is_none()
        && git(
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
    let status = git(
        &t.path,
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

/// Parses the complete read-only inventory used for both local and remote removal.
fn parse_removed_files(status: &str) -> io::Result<Vec<Value>> {
    if !status.is_empty() && !status.ends_with('\0') {
        return Err(invalid("Git file inventory is incomplete."));
    }
    let mut records = status.split_terminator('\0');
    let mut files = Vec::new();
    while let Some(record) = records.next() {
        let (code, path) = record
            .split_at_checked(3)
            .filter(|(code, path)| code.ends_with(' ') && !path.is_empty())
            .ok_or_else(|| invalid("Invalid Git file inventory."))?;
        let kind = match code {
            "?? " => "untracked",
            "!! " => "ignored",
            _ => "tracked",
        };
        files.push(json!({"path":path,"kind":kind}));
        if code.contains(['R', 'C']) && records.next().is_none_or(str::is_empty) {
            return Err(invalid("Git rename inventory is incomplete."));
        }
    }
    Ok(files)
}
