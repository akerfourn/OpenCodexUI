use std::path::Path;
use std::{fs, io};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_git_worktrees::{
    lexical_absolute, literal_directory, native_path, path_within, same_path,
};
use crate::native_profile::{self, string};
use crate::native_runtime::{Connected, Context, required};
use crate::native_workspace;
use crate::native_worktree_activity::source_guard;
use crate::native_worktree_create_git::CreationGit;
use crate::source_paths::SourcePaths;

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

/// Handles source-owned Git checkout creation with the shared SQLite journal.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let mut database = native_profile::write_connection(&context.cache)?;
    match method {
        "projectWorkspaces.create" => create(context, &mut database, &request["input"]),
        "projectWorkspaces.creations.reconcile" => {
            reconcile(context, &mut database, required(request, "creationId")?)
        }
        _ => crate::native_worktree_discovery::execute(context, &mut database, request),
    }
}

/// Checks that a project owns its current host-accessible primary before inspecting Git.
pub(crate) fn primary(
    context: &Context,
    database: &Connection,
    project: &str,
    source: &str,
) -> io::Result<(String, String)> {
    require_host_filesystem(context, source)?;
    find_primary(database, project, source)
}

/// Reads the source-owned primary path from SQLite without inspecting its filesystem.
pub(crate) fn find_primary(
    database: &Connection,
    project: &str,
    source: &str,
) -> io::Result<(String, String)> {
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

/// Allows host Git and filesystem calls only for sources that share the host filesystem.
pub(crate) fn require_host_filesystem(context: &Context, source: &str) -> io::Result<()> {
    let owner = Source::select(&context.cache, Some(source), &context.settings)?;
    if !owner.has_local_access() {
        return Err(invalid(
            "This operation requires access to the host filesystem.",
        ));
    }
    Ok(())
}

/// Journals the operation before invoking Git and publishes only a confirmed exact checkout.
fn create(context: &Context, database: &mut Connection, input: &Value) -> io::Result<Value> {
    let project = required(input, "projectId")?;
    let source = required(input, "sourceId")?;
    let (primary, checkout) = find_primary(database, project, source)?;
    let owner = Source::select(&context.cache, Some(source), &context.settings)?;
    let _guard = owner
        .is_remote()
        .then(|| source_guard(context, source, true))
        .transpose()?;
    let client = context.connect(Some(source), false, false, false)?;
    client.verify_current(database)?;
    let git = CreationGit(owner.is_remote().then_some(&client));
    let configuration = client.call(
        "opencodex/config/read",
        json!({"workingDirectory": checkout}),
    )?;
    if !client
        .paths
        .trusted(&configuration["config"]["projects"], &checkout)
    {
        return Err(invalid(
            "Trust the project in its Codex source before creating a worktree.",
        ));
    }
    let workspace = Uuid::new_v4().to_string();
    let (destination, root) =
        destination_for(context, input, project, source, &workspace, client.paths)?;
    if client.paths.contains(&checkout, &destination)? {
        return Err(invalid(
            "Choose a destination outside the primary checkout.",
        ));
    }
    let destination = if client.paths == SourcePaths::Host {
        prepare_local_destination(&checkout, &destination, root.as_deref(), project)?
    } else {
        git.remote_destination(&checkout, &destination, root.as_deref(), project)?;
        destination
    };
    let repository = git.repository(&checkout)?;
    let entries = git.inventory(&checkout)?;
    if !entries
        .iter()
        .any(|entry| git.same(&entry.path, &checkout) && !entry.unavailable)
        || entries
            .iter()
            .any(|entry| git.same(&entry.path, &destination))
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
            git.git(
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
    let head = git
        .git(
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
    git.prepare_mutation(&creation.checkout)?;
    reserve_creation(database, &creation, start, root.as_deref(), &client)?;
    let args = match mode {
        "newBranch" => vec![
            "worktree",
            "add",
            "-b",
            name.unwrap(),
            "--",
            &creation.destination,
            &creation.head,
        ],
        "existingBranch" => vec![
            "worktree",
            "add",
            "--",
            &creation.destination,
            name.unwrap(),
        ],
        _ => vec![
            "worktree",
            "add",
            "--detach",
            "--",
            &creation.destination,
            &creation.head,
        ],
    };
    if let Err(failure) = git.create(
        database,
        &creation.checkout,
        &creation.destination,
        &creation.repository,
        &creation.id,
        &args,
    ) {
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
    publish(context, database, &creation, &git, false)
}

/// Prepares a host destination using native filesystem checks.
fn prepare_local_destination(
    checkout: &str,
    destination: &str,
    root: Option<&str>,
    project: &str,
) -> io::Result<String> {
    let target = Path::new(destination);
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
    let primary_path = native_path(Path::new(checkout))?;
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
    Ok(destination)
}

/// Acquires the same durable repository and destination exclusion as the compatibility backend.
fn reserve_creation(
    database: &mut Connection,
    creation: &Creation,
    start: &Value,
    root: Option<&str>,
    client: &Connected<'_>,
) -> io::Result<()> {
    let transaction = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    client.verify_current(&transaction)?;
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
    let (creation, confirmed) = database
        .query_row(
            "SELECT id,workspace_id,project_id,source_id,primary_workspace_id,project_path,
        repository_path,destination_path,COALESCE(name,workspace_id),expected_head,expected_branch,git_confirmed
        FROM workspace_creations WHERE id=? AND state IN ('submitting','uncertain')",
            [id],
            |row| {
                Ok((Creation {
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
                }, row.get::<_, bool>(11)?))
            },
        )
        .optional()
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            invalid("Git completion has not been confirmed. The operation remains reserved.")
        })?;
    let owner = Source::select(&context.cache, Some(&creation.source), &context.settings)?;
    if !owner.is_remote() && !confirmed {
        return Err(invalid(
            "Git completion has not been confirmed. The operation remains reserved.",
        ));
    }
    let _guard = owner
        .is_remote()
        .then(|| source_guard(context, &creation.source, true))
        .transpose()?;
    let client = if owner.is_remote() {
        Some(context.connect(Some(&creation.source), false, false, false)?)
    } else {
        require_host_filesystem(context, &creation.source)?;
        None
    };
    let git = CreationGit(client.as_ref());
    if !confirmed {
        git.verify_receipt(&creation.destination, &creation.repository, id)?;
    }
    publish(context, database, &creation, &git, !confirmed)
}

/// Revalidates source, Git identity and the precise expected HEAD before publishing metadata.
fn publish(
    context: &Context,
    database: &mut Connection,
    creation: &Creation,
    git: &CreationGit<'_, '_>,
    receipt_verified: bool,
) -> io::Result<Value> {
    if !git.same(&git.repository(&creation.checkout)?, &creation.repository)
        || !git.same(
            &git.repository(&creation.destination)?,
            &creation.repository,
        )
        || !git.inventory(&creation.checkout)?.iter().any(|entry| {
            !entry.unavailable
                && git.same(&entry.path, &creation.destination)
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
    if let Some(client) = git.0 {
        client.verify_current(&transaction)?;
    }
    if find_primary(&transaction, &creation.project, &creation.source)?
        != (creation.primary.clone(), creation.checkout.clone())
    {
        return Err(invalid(
            "The project's primary checkout changed during creation.",
        ));
    }
    let rows = transaction
        .execute(
            "DELETE FROM workspace_creations WHERE id=?1 AND (git_confirmed=1 OR ?2)",
            params![creation.id, receipt_verified],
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

/// Converts a managed root selection or explicit path into a frozen destination.
pub(crate) fn destination(
    context: &Context,
    input: &Value,
    project: &str,
    source: &str,
    workspace: &str,
) -> io::Result<(String, Option<String>)> {
    destination_for(
        context,
        input,
        project,
        source,
        workspace,
        SourcePaths::Host,
    )
}

/// Resolves configured roots in the selected source's path space.
pub(crate) fn destination_for(
    context: &Context,
    input: &Value,
    project: &str,
    source: &str,
    workspace: &str,
    paths: SourcePaths,
) -> io::Result<(String, Option<String>)> {
    if let Some(path) = string(&input["destinationPath"]) {
        if !input["rootId"].is_null() {
            return Err(invalid("Choose a storage root or custom path."));
        }
        return Ok((paths.normalize(path)?, None));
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
    if paths != SourcePaths::Host {
        let root = paths.normalize(root)?;
        return Ok((
            paths.join(&paths.join(&root, project), workspace),
            Some(root),
        ));
    }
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
