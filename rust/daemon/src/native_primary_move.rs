use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "native_primary_move_git.rs"]
mod git_links;
use git_links::Registry;

use super::journal_entries::{busy, delete_intent, relocate_path};
use super::{changed, missing, move_destination, require_trust};
use crate::application_wire::invalid;
use crate::native_directory;
use crate::native_git_worktrees::{lexical_absolute, path_within, same_path};
use crate::native_runtime::{Connected, Context, required};
use crate::native_worktree_activity::{require_idle, source_guard};
use crate::native_worktrees::primary;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    identity: String,
    members: Vec<Member>,
    git: Option<Registry>,
}

#[derive(Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Member {
    workspace_id: String,
    path: String,
    destination_path: String,
}

struct PrincipalMove {
    id: String,
    project: String,
    source: String,
    primary: String,
    from: String,
    to: String,
    snapshot: Snapshot,
}

/// Routes the principal move from the catalogue role, independent of Git topology.
pub(super) fn requested(db: &Connection, request: &Value) -> io::Result<bool> {
    let id = required(request, "workspaceId")?;
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_workspaces WHERE id=? AND is_primary=1)",
        [id],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}

/// Separates recovery by journal evidence, including operations saved by the compatibility backend.
pub(super) fn pending(db: &Connection, id: &str) -> io::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM workspace_moves WHERE id=? AND primary_snapshot IS NOT NULL)",
        [id],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}

/// Reserves the entire project, then performs exactly one same-filesystem rename.
pub(super) fn run(context: &Context, db: &mut Connection, request: &Value) -> io::Result<Value> {
    let project = required(request, "projectId")?;
    let source = required(request, "sourceId")?;
    let _guard = source_guard(context, source, true)?;
    let (primary_id, from) = primary(context, db, project, source)?;
    if request["workspaceId"] != primary_id || request["expectedPath"] != from {
        return Err(invalid(
            "Review the current principal workspace path before moving it.",
        ));
    }
    if !request["destinationPath"].is_string() && !request["rootId"].is_string() {
        return Err(invalid(
            "Choose an explicit destination for the principal workspace.",
        ));
    }
    let (to, root) = move_destination(context, request, project, source, &primary_id, &from)?;
    if !missing(&to)? {
        return Err(invalid("The destination directory already exists."));
    }
    let client = context.connect(Some(source), false, false, false)?;
    require_trust(&client, &from)?;
    let snapshot = Snapshot {
        identity: native_directory::identity(Path::new(&from))?,
        members: members(db, project, source, &from, &to)?,
        git: git_links::capture(&from, &to)?,
    };
    if snapshot.members.iter().any(|member| {
        member.workspace_id != primary_id
            && !snapshot
                .git
                .as_ref()
                .is_some_and(|git| git.contains(&member.path))
    }) {
        return Err(invalid(
            "Every available secondary must belong to the verified Git worktree inventory.",
        ));
    }
    let movement = PrincipalMove {
        id: Uuid::new_v4().to_string(),
        project: project.into(),
        source: source.into(),
        primary: primary_id,
        from,
        to,
        snapshot,
    };
    reserve(db, &movement, root.as_deref())?;
    if let Err(error) = inactive(&client, db, &movement, false).and_then(|()| original(&movement)) {
        delete_intent(db, &movement.id, true, true)?;
        return Err(error);
    }
    let outcome = dispatch(&client, db, &movement);
    announce(context, project, source)?;
    outcome.map(|()| Value::Null)
}

/// Reconciles only database and Git evidence. The directory rename is never repeated.
pub(super) fn reconcile(context: &Context, db: &mut Connection, id: &str) -> io::Result<Value> {
    let (movement, state, exit) = db
        .query_row(
            "SELECT project_id, source_id, workspace_id, workspace_path,
        destination_path, primary_snapshot, state, git_exit_code FROM workspace_moves WHERE id=?",
            [id],
            |row| {
                let snapshot: String = row.get(5)?;
                let snapshot = serde_json::from_str(&snapshot).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        5,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
                Ok((
                    PrincipalMove {
                        id: id.into(),
                        project: row.get(0)?,
                        source: row.get(1)?,
                        primary: row.get(2)?,
                        from: row.get(3)?,
                        to: row.get(4)?,
                        snapshot,
                    },
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<i32>>(7)?,
                ))
            },
        )
        .map_err(io::Error::other)?;
    let frozen = primary(context, db, &movement.project, &movement.source)?;
    let _guard = source_guard(context, &movement.source, true)?;
    if frozen != (movement.primary.clone(), movement.from.clone()) {
        return Err(invalid("The principal workspace identity changed."));
    }
    if state == "preparing" {
        delete_intent(db, id, true, true)?;
    } else {
        let client = context.connect(Some(&movement.source), false, false, false)?;
        recover(&client, db, &movement, exit)?;
    }
    announce(context, &movement.project, &movement.source)?;
    Ok(Value::Null)
}

/// Refreshes the project navigation as well as worktree state after principal maintenance.
fn announce(context: &Context, project: &str, source: &str) -> io::Result<()> {
    changed(context, project, source)?;
    context.emit(json!({"type":"projects.updated","projects":crate::application_catalog::projects(&context.cache)?}))
}

/// Captures the same workspace paths that the legacy primary snapshot reserves.
fn members(
    db: &Connection,
    project: &str,
    source: &str,
    from: &str,
    to: &str,
) -> io::Result<Vec<Member>> {
    let mut statement = db
        .prepare(
            "SELECT id,path,source_id FROM project_workspaces
        WHERE project_id=? AND removed_at IS NULL ORDER BY id",
        )
        .map_err(io::Error::other)?;
    let rows = statement
        .query_map([project], |row| {
            Ok((
                row.get(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(io::Error::other)?;
    rows.map(|row| {
        let (workspace_id, path, owner) = row.map_err(io::Error::other)?;
        if owner.as_deref() != Some(source) {
            return Err(invalid(
                "Project workspaces must have the same owning source before a principal move.",
            ));
        }
        let destination_path = moved_path(&path, from, to)?;
        Ok(Member {
            workspace_id,
            path,
            destination_path,
        })
    })
    .collect()
}

/// Translates members nested under the moved directory and retains separate worktrees.
fn moved_path(path: &str, from: &str, to: &str) -> io::Result<String> {
    if same_path(path, from) {
        return Ok(to.to_owned());
    }
    if !path_within(path, from) {
        return Ok(path.to_owned());
    }
    let relative: std::path::PathBuf = Path::new(path)
        .components()
        .skip(Path::new(from).components().count())
        .collect();
    lexical_absolute(&Path::new(to).join(relative))
}

/// Freezes ownership for every catalogue member before any physical mutation.
fn reserve(db: &mut Connection, movement: &PrincipalMove, root: Option<&str>) -> io::Result<()> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    verify_members(&tx, movement)?;
    if busy(&tx, &movement.source, None)? {
        return Err(invalid(
            "This source already has a reserved execution or workspace operation.",
        ));
    }
    let common = movement
        .snapshot
        .git
        .as_ref()
        .map_or(movement.from.as_str(), |git| &git.common_directory);
    let snapshot = serde_json::to_string(&movement.snapshot).map_err(io::Error::other)?;
    tx.execute("INSERT INTO workspace_moves (id,workspace_id,project_id,source_id,primary_workspace_id,
        project_path,workspace_path,repository_path,destination_path,git_directory,root_path,expected_head,
        expected_branch,state,primary_snapshot)
        VALUES (?1,?2,?3,?4,?2,?5,?5,?6,?7,?6,?8,'',NULL,'preparing',?9)",
        params![movement.id,movement.primary,movement.project,movement.source,
        movement.from,common,movement.to,root,snapshot]).map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)
}

/// Requires the frozen catalogue to remain complete and its destination free of foreign ownership.
fn verify_members(db: &Connection, movement: &PrincipalMove) -> io::Result<()> {
    let actual = members(
        db,
        &movement.project,
        &movement.source,
        &movement.from,
        &movement.to,
    )?;
    if !actual
        .iter()
        .any(|member| member.workspace_id == movement.primary && member.path == movement.from)
        || actual.len() != movement.snapshot.members.len()
        || actual
            .iter()
            .any(|member| !movement.snapshot.members.contains(member))
    {
        return Err(invalid(
            "Project workspace identities changed during movement.",
        ));
    }
    let mut statement = db
        .prepare(
            "SELECT path FROM project_workspaces
        WHERE source_id=? AND project_id!=? AND removed_at IS NULL",
        )
        .map_err(io::Error::other)?;
    for path in statement
        .query_map(params![movement.source, movement.project], |row| {
            row.get::<_, String>(0)
        })
        .map_err(io::Error::other)?
    {
        let path = path.map_err(io::Error::other)?;
        if overlaps(&path, &movement.from) || overlaps(&path, &movement.to) {
            return Err(invalid(
                "Another project owns a directory inside the affected workspace locations.",
            ));
        }
    }
    Ok(())
}

/// Checks live work for every known checkout, including Git worktrees outside the project's catalogue.
fn inactive(
    client: &Connected<'_>,
    db: &Connection,
    movement: &PrincipalMove,
    moved: bool,
) -> io::Result<()> {
    let mut paths = BTreeSet::new();
    for member in &movement.snapshot.members {
        let location = if moved {
            &member.destination_path
        } else {
            &member.path
        };
        let previous =
            (moved && member.path != member.destination_path).then_some(member.path.as_str());
        let compose: bool = db
            .query_row(
                "SELECT compose_used FROM project_workspaces WHERE id=?",
                [&member.workspace_id],
                |row| row.get(0),
            )
            .map_err(io::Error::other)?;
        crate::native_compose::require_idle(
            client,
            location,
            previous,
            Some((&movement.project, &member.workspace_id, compose)),
        )?;
        paths.insert(location.as_str());
        paths.extend(previous);
    }
    if let Some(git) = &movement.snapshot.git {
        for checkout in git.checkouts.iter().filter(|checkout| !checkout.bare) {
            let location = if moved {
                &checkout.destination_path
            } else {
                &checkout.path
            };
            if paths.insert(location) {
                let previous = (moved && checkout.path != checkout.destination_path)
                    .then_some(checkout.path.as_str());
                crate::native_compose::require_idle(client, location, previous, None)?;
            }
        }
    }
    require_idle(client, &paths.into_iter().collect::<Vec<_>>())
}

/// Rechecks the original directory, complete registry and positively absent destination.
fn original(movement: &PrincipalMove) -> io::Result<()> {
    if !missing(&movement.to)?
        || native_directory::identity(Path::new(&movement.from))? != movement.snapshot.identity
        || git_links::capture(&movement.from, &movement.to)? != movement.snapshot.git
    {
        return Err(invalid(
            "The original project or its Git worktree inventory changed.",
        ));
    }
    Ok(())
}

/// Marks dispatch before renaming and persists the observed syscall result before recovery.
fn dispatch(
    client: &Connected<'_>,
    db: &mut Connection,
    movement: &PrincipalMove,
) -> io::Result<()> {
    let rows = db
        .execute(
            "UPDATE workspace_moves SET state='submitting' WHERE id=? AND state='preparing'",
            [&movement.id],
        )
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid("Principal move reservation changed."));
    }
    let result = native_directory::rename_once(Path::new(&movement.from), Path::new(&movement.to));
    let code = i32::from(result.is_err());
    db.execute("UPDATE workspace_moves SET state='uncertain',git_exit_code=? WHERE id=? AND state='submitting'",
        params![code,movement.id]).map_err(io::Error::other)?;
    let outcome = recover(client, db, movement, Some(code));
    result.and(outcome)
}

/// Distinguishes an observed rename, an observed failure, and an ambiguous pair of endpoints.
fn recover(
    client: &Connected<'_>,
    db: &mut Connection,
    movement: &PrincipalMove,
    code: Option<i32>,
) -> io::Result<()> {
    let old_missing = missing(&movement.from)?;
    let new_missing = missing(&movement.to)?;
    if old_missing && !new_missing {
        return finish(client, db, movement);
    }
    if !old_missing && new_missing && code.is_some_and(|code| code != 0) {
        original(movement)?;
        return delete_intent(db, &movement.id, true, false);
    }
    Err(invalid(
        "Project move outcome is uncertain; both paths remain reserved for recovery.",
    ))
}

/// Repairs verified Git links and publishes all new paths and rebind markers atomically.
fn finish(client: &Connected<'_>, db: &mut Connection, movement: &PrincipalMove) -> io::Result<()> {
    let after = native_directory::inspect(Path::new(&movement.to))?;
    if after.identity != movement.snapshot.identity {
        return Err(invalid(
            "Moved project directory identity could not be verified.",
        ));
    }
    verify_members(db, movement)?;
    inactive(client, db, movement, true)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    verify_members(&tx, movement)?;
    // Keep the reservation visible to other writers until the local repair and publication finish.
    delete_intent(&tx, &movement.id, true, false)?;
    git_links::repair(movement, &after)?;
    if !missing(&movement.from)? {
        return Err(invalid(
            "The previous project directory reappeared during recovery.",
        ));
    }
    for member in &movement.snapshot.members {
        if member.path != member.destination_path {
            relocate_path(
                &tx,
                &movement.project,
                &member.workspace_id,
                &member.path,
                &member.destination_path,
            )?;
        }
    }
    tx.execute("INSERT INTO workspace_thread_relocations(thread_id,workspace_id,previous_path)
        SELECT id,current_workspace_id,cwd FROM threads WHERE project_id=? AND current_workspace_id IS NOT NULL
        ON CONFLICT(thread_id) DO NOTHING", [&movement.project]).map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)
}

/// Rejects equal or nested locations in either direction.
fn overlaps(left: &str, right: &str) -> bool {
    same_path(left, right) || path_within(left, right) || path_within(right, left)
}
