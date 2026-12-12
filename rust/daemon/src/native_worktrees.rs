use std::path::Path;
use std::{fs, io};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_git_worktrees::{
    git, inventory, lexical_absolute, literal_directory, native_path, path_within, repository,
    same_path, trusted,
};
use crate::native_profile::{self, string};
use crate::native_runtime::{Context, required};
use crate::native_workspace;

struct Creation {
    id: String,
    workspace: String,
    project: String,
    source: String,
    primary: String,
    checkout: String,
    repository: String,
    destination: String,
    name: String,
    head: String,
    branch: Option<String>,
}

/// Handles local Git checkout lifecycle with the shared SQLite journal.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let mut database = native_profile::write_connection(&context.cache)?;
    match method {
        "projectWorkspaces.create" => create(context, &mut database, &request["input"]),
        "projectWorkspaces.creations.reconcile" => {
            reconcile(context, &mut database, required(request, "creationId")?)
        }
        _ => discover(context, &mut database, request),
    }
}

/// Checks that a project owns its current local primary before inspecting Git.
pub(crate) fn primary(
    context: &Context,
    database: &Connection,
    project: &str,
    source: &str,
) -> io::Result<(String, String)> {
    require_local(context, source)?;
    database
        .query_row(
            "SELECT w.id, w.path FROM project_workspaces w JOIN projects p ON p.id = w.project_id
        WHERE w.project_id = ? AND w.source_id = ? AND w.source_id = p.source_id AND w.path = p.path
        AND w.is_primary = 1 AND w.removed_at IS NULL AND p.kind = 'project'",
            params![project, source],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(io::Error::other)
}

/// Restricts host Git and filesystem calls to explicitly local sources.
pub(crate) fn require_local(context: &Context, source: &str) -> io::Result<()> {
    if Source::select(&context.cache, Some(source), &context.settings)?.kind != "local" {
        return Err(invalid("This operation requires a local source."));
    }
    Ok(())
}

/// Journals the operation before invoking Git and publishes only a confirmed exact checkout.
fn create(context: &Context, database: &mut Connection, input: &Value) -> io::Result<Value> {
    let project = required(input, "projectId")?;
    let source = required(input, "sourceId")?;
    let (primary, checkout) = primary(context, database, project, source)?;
    let client = context.connect(Some(source), false, false, false)?;
    let configuration = client.call(
        "opencodex/config/read",
        json!({"workingDirectory": checkout}),
    )?;
    if !trusted(&configuration["config"]["projects"], &checkout) {
        return Err(invalid(
            "Trust the project in its Codex source before creating a worktree.",
        ));
    }
    let workspace = Uuid::new_v4().to_string();
    let (destination, root) = destination(context, input, project, source, &workspace)?;
    let target = Path::new(&destination);
    if same_path(&destination, &checkout) || path_within(&destination, &checkout) {
        return Err(invalid(
            "Choose a destination outside the primary checkout.",
        ));
    }
    if let Some(root) = &root {
        literal_directory(Path::new(root))?;
        let parent = Path::new(root).join(project);
        match fs::create_dir(&parent) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let parent = target
        .parent()
        .ok_or_else(|| invalid("Expected a destination parent."))?;
    let leaf = target
        .file_name()
        .ok_or_else(|| invalid("Expected a destination name."))?;
    literal_directory(parent)?;
    let destination = lexical_absolute(&Path::new(&native_path(parent)?).join(leaf))?;
    let primary_path = native_path(Path::new(&checkout))?;
    if same_path(&destination, &primary_path) || path_within(&destination, &primary_path) {
        return Err(invalid(
            "Choose a destination outside the primary checkout.",
        ));
    }
    match fs::symlink_metadata(&destination) {
        Ok(_) => return Err(invalid("The destination already exists.")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let repository = repository(&checkout)?;
    let entries = inventory(&checkout)?;
    if !entries
        .iter()
        .any(|entry| same_path(&entry.path, &checkout) && !entry.unavailable)
        || entries
            .iter()
            .any(|entry| same_path(&entry.path, &destination))
    {
        return Err(invalid(
            "The primary or destination does not match Git's worktree inventory.",
        ));
    }
    let start = &input["start"];
    let mode = required(start, "mode")?;
    let name = match mode {
        "existingBranch" | "newBranch" => {
            let branch = required(start, "branchName")?;
            if branch.starts_with('-') || branch == "HEAD" {
                return Err(invalid("Invalid branch name."));
            }
            git(
                &checkout,
                &["check-ref-format", &format!("refs/heads/{branch}")],
            )?;
            Some(branch)
        }
        "detached" => None,
        _ => return Err(invalid("Unknown checkout mode.")),
    };
    let branch = name.map(|name| format!("refs/heads/{name}"));
    let revision = if mode == "existingBranch" {
        branch.as_deref().unwrap()
    } else {
        required(start, "startPoint")?
    };
    let head = git(
        &checkout,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{revision}^{{commit}}"),
        ],
    )?
    .trim()
    .to_owned();
    if !matches!(head.len(), 40 | 64) || !head.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid("Git did not identify a complete commit."));
    }
    let label = string(&input["name"])
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| native_profile::path_name(&destination).unwrap_or("Workspace"))
        .to_owned();
    if label.chars().count() > 100 || label.chars().any(char::is_control) {
        return Err(invalid("Invalid workspace name."));
    }
    let creation = Creation {
        id: Uuid::new_v4().to_string(),
        workspace,
        project: project.to_owned(),
        source: source.to_owned(),
        primary,
        checkout,
        repository,
        destination,
        name: label,
        head,
        branch,
    };
    reserve_creation(database, &creation, start, root.as_deref())?;
    let result = match mode {
        "newBranch" => git(
            &creation.checkout,
            &[
                "worktree",
                "add",
                "-b",
                name.unwrap(),
                "--",
                &creation.destination,
                &creation.head,
            ],
        ),
        "existingBranch" => git(
            &creation.checkout,
            &[
                "worktree",
                "add",
                "--",
                &creation.destination,
                name.unwrap(),
            ],
        ),
        _ => git(
            &creation.checkout,
            &[
                "worktree",
                "add",
                "--detach",
                "--",
                &creation.destination,
                &creation.head,
            ],
        ),
    };
    if let Err(failure) = result {
        database
            .execute(
                "UPDATE workspace_creations SET state = 'uncertain' WHERE id = ?",
                [&creation.id],
            )
            .map_err(io::Error::other)?;
        return Err(failure);
    }
    database
        .execute(
            "UPDATE workspace_creations SET git_confirmed = 1 WHERE id = ?",
            [&creation.id],
        )
        .map_err(io::Error::other)?;
    publish(context, database, &creation)
}

/// Acquires the same durable repository and destination exclusion as the compatibility backend.
fn reserve_creation(
    database: &mut Connection,
    creation: &Creation,
    start: &Value,
    root: Option<&str>,
) -> io::Result<()> {
    let transaction = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let rows = transaction.execute("INSERT INTO workspace_creations
        (id,workspace_id,project_id,source_id,primary_workspace_id,project_path,repository_path,destination_path,
         start_json,state,expected_head,expected_branch,name,root_path)
        SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,'submitting',?10,?11,?12,?13
        WHERE EXISTS(SELECT 1 FROM project_workspaces WHERE id=?5 AND project_id=?3 AND source_id=?4
                     AND path=?6 AND is_primary=1 AND removed_at IS NULL)
          AND NOT EXISTS(SELECT 1 FROM project_workspaces WHERE source_id=?4 AND path=?8 AND removed_at IS NULL)",
        params![creation.id,creation.workspace,creation.project,creation.source,creation.primary,creation.checkout,
            creation.repository,creation.destination,start.to_string(),creation.head,creation.branch,creation.name,root])
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid(
            "The primary or destination changed before creation.",
        ));
    }
    transaction.commit().map_err(io::Error::other)
}

/// Recovers confirmed Git work without retrying a mutation or cancelling a live reservation.
fn reconcile(context: &Context, database: &mut Connection, id: &str) -> io::Result<Value> {
    let creation = database
        .query_row(
            "SELECT id,workspace_id,project_id,source_id,primary_workspace_id,project_path,
        repository_path,destination_path,COALESCE(name,workspace_id),expected_head,expected_branch
        FROM workspace_creations WHERE id=? AND git_confirmed=1",
            [id],
            |row| {
                Ok(Creation {
                    id: row.get(0)?,
                    workspace: row.get(1)?,
                    project: row.get(2)?,
                    source: row.get(3)?,
                    primary: row.get(4)?,
                    checkout: row.get(5)?,
                    repository: row.get(6)?,
                    destination: row.get(7)?,
                    name: row.get(8)?,
                    head: row.get(9)?,
                    branch: row.get(10)?,
                })
            },
        )
        .optional()
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            invalid("Git completion has not been confirmed. The operation remains reserved.")
        })?;
    require_local(context, &creation.source)?;
    publish(context, database, &creation)
}

/// Revalidates source, Git identity and the precise expected HEAD before publishing metadata.
fn publish(context: &Context, database: &mut Connection, creation: &Creation) -> io::Result<Value> {
    if !same_path(&repository(&creation.checkout)?, &creation.repository)
        || !same_path(&repository(&creation.destination)?, &creation.repository)
        || !inventory(&creation.checkout)?.iter().any(|entry| {
            !entry.unavailable
                && same_path(&entry.path, &creation.destination)
                && entry.head == creation.head
                && entry.branch == creation.branch
        })
    {
        return Err(invalid(
            "Git checkout does not match the confirmed creation.",
        ));
    }
    let transaction = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let rows = transaction
        .execute(
            "DELETE FROM workspace_creations WHERE id=? AND git_confirmed=1",
            [&creation.id],
        )
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid("Workspace creation has already been handled."));
    }
    transaction
        .execute(
            "INSERT INTO project_workspaces (id,project_id,source_id,source_key,path,name,managed)
        VALUES (?1,?2,?3,?3,?4,?5,1)",
            params![
                creation.workspace,
                creation.project,
                creation.source,
                creation.destination,
                creation.name
            ],
        )
        .map_err(io::Error::other)?;
    transaction.commit().map_err(io::Error::other)?;
    changed(context, &creation.project, &creation.source)?;
    native_workspace::list(database, &creation.project)
        .map_err(io::Error::other)?
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["id"] == creation.workspace)
        .cloned()
        .ok_or_else(|| invalid("Published workspace is unavailable."))
}

/// Registers independently verified Git checkouts while leaving existing catalogue identities intact.
fn discover(context: &Context, database: &mut Connection, request: &Value) -> io::Result<Value> {
    let project = required(request, "projectId")?;
    let source = required(request, "sourceId")?;
    let (primary, checkout) = primary(context, database, project, source)?;
    let common = repository(&checkout)?;
    let mut skipped = Vec::new();
    let mut candidates = Vec::new();
    for entry in inventory(&checkout)? {
        if same_path(&entry.path, &checkout) {
            continue;
        }
        if entry.unavailable || literal_directory(Path::new(&entry.path)).is_err() {
            skipped.push(json!({"path": entry.path, "reason": "unavailable"}));
        } else if !repository(&entry.path).is_ok_and(|directory| same_path(&directory, &common)) {
            skipped.push(json!({"path": entry.path, "reason": "repositoryMismatch"}));
        } else {
            candidates.push(entry.path);
        }
    }
    let transaction = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let unchanged = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM project_workspaces WHERE id=? AND project_id=?
        AND source_id=? AND path=? AND is_primary=1 AND removed_at IS NULL)",
            params![primary, project, source, checkout],
            |row| row.get::<_, bool>(0),
        )
        .map_err(io::Error::other)?;
    if !unchanged {
        return Err(invalid("The primary workspace changed during discovery."));
    }
    for path in candidates {
        if let Some(reason) = discovery_conflict(&transaction, project, source, &path)? {
            if reason != "known" {
                skipped.push(json!({"path": path, "reason": reason}));
            }
            continue;
        }
        transaction
            .execute(
                "INSERT INTO project_workspaces (id,project_id,source_id,source_key,path,name)
            VALUES (?1,?2,?3,?3,?4,?5)",
                params![
                    Uuid::new_v4().to_string(),
                    project,
                    source,
                    path,
                    native_profile::path_name(&path)
                ],
            )
            .map_err(io::Error::other)?;
    }
    transaction.commit().map_err(io::Error::other)?;
    changed(context, project, source)?;
    Ok(
        json!({"workspaces": native_workspace::list(database, project).map_err(io::Error::other)?, "skipped": skipped}),
    )
}

/// Classifies existing journal or catalogue ownership inside the writer transaction.
fn discovery_conflict(
    database: &Connection,
    project: &str,
    source: &str,
    path: &str,
) -> io::Result<Option<String>> {
    database.query_row("SELECT CASE
         WHEN EXISTS(SELECT 1 FROM workspace_creations WHERE source_id=?1 AND destination_path=?2) THEN 'creationPending'
         WHEN EXISTS(SELECT 1 FROM project_workspaces WHERE source_id=?1 AND path=?2 AND project_id<>?3) THEN 'anotherProject'
         WHEN EXISTS(SELECT 1 FROM project_workspaces WHERE source_id=?1 AND path=?2 AND removed_at IS NOT NULL) THEN 'removed'
         WHEN EXISTS(SELECT 1 FROM project_workspaces WHERE source_id=?1 AND path=?2) THEN 'known'
         ELSE NULL END", params![source,path,project], |row| row.get(0)).map_err(io::Error::other)
}

/// Converts a managed root selection or explicit path into a frozen destination.
pub(crate) fn destination(
    context: &Context,
    input: &Value,
    project: &str,
    source: &str,
    workspace: &str,
) -> io::Result<(String, Option<String>)> {
    if let Some(path) = string(&input["destinationPath"]) {
        if !input["rootId"].is_null() {
            return Err(invalid("Choose a storage root or custom path."));
        }
        return Ok((lexical_absolute(Path::new(path))?, None));
    }
    if !project
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(invalid("Invalid workspace storage project identity."));
    }
    let id = string(&input["rootId"]);
    let root = context.settings["workspaceRoots"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|root| {
            root["sourceId"] == source
                && id.map_or(root["isDefault"] == true, |id| root["id"] == id)
        })
        .and_then(|root| string(&root["path"]))
        .ok_or_else(|| invalid("Choose a workspace root or custom path."))?;
    literal_directory(Path::new(root))?;
    let root = native_path(Path::new(root))?;
    Ok((
        lexical_absolute(&Path::new(&root).join(project).join(workspace))?,
        Some(root),
    ))
}

/// Refreshes the logical project's catalogue after a committed change.
pub(crate) fn changed(context: &Context, project: &str, source: &str) -> io::Result<()> {
    context.emit(json!({"type":"projectWorkspaces.changed","projectId":project,"sourceId":source}))
}
