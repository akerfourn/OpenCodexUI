use std::path::Path;
use std::{fs, io};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_catalog::{self, Source};
use crate::application_wire::invalid;
use crate::native_profile::{self, string};
use crate::native_runtime::{Context, required};
use crate::native_tools::Git;
use crate::native_worktree_activity::{git_guard, source_guard};
use crate::source_files;
use crate::source_paths::normalize_posix;

/// Opens a project and registers a source-owned directory and its primary workspace together.
pub(crate) fn open(context: &Context, request: &Value) -> io::Result<Value> {
    let path = required(request, "projectPath")?;
    let requested = string(&request["sourceId"]);
    let project = match native_profile::project(&context.cache, requested, path) {
        Ok(project) => project,
        Err(_) => register(context, path, requested, request["createIfMissing"] == true)?,
    };
    publish_opened(context, project)
}

/// Clones into the chosen source and publishes the catalogue only after Git completed.
pub(crate) fn clone_project(context: &Context, request: &Value) -> io::Result<Value> {
    let source = Source::select(
        &context.cache,
        Some(required(request, "sourceId")?),
        &context.settings,
    )?;
    let repository = required(request, "repositoryUrl")?.trim();
    if repository.is_empty()
        || repository.starts_with('-')
        || repository.contains(['\r', '\n', '\0'])
    {
        return Err(invalid("A Git repository address is required."));
    }
    let (destination, parent) = clone_paths(&source, required(request, "destinationPath")?.trim())?;
    let _source_guard = source_guard(context, &source.id, false)?;
    let _destination_guard = git_guard(context, &source.id, &destination)?;
    let client = context.connect(Some(&source.id), false, false, false)?;
    let mut database = native_profile::write_connection(&context.cache)?;
    source.verify_current(&database)?;
    client.verify_current(&database)?;
    validate_clone_destination(&client, &parent, &destination)?;
    let git = Git::from_source(parent, client);
    git.clone_into(repository, &destination)?;
    source_files::literal_directory(git.source()?, &destination)?;
    let project = persist_project(context, &mut database, &source, &destination)?;
    if source.is_remote() {
        crate::native_runtime::report_source_ready(context, &Source::list(&context.cache)?)?;
    }
    publish_opened(context, project)
}

/// Checks the parent and any existing entry before letting Git populate the destination.
fn validate_clone_destination(
    client: &crate::native_runtime::Connected<'_>,
    parent: &str,
    destination: &str,
) -> io::Result<()> {
    let exists = if client.paths == crate::source_paths::SourcePaths::Posix {
        let name = destination
            .rsplit('/')
            .next()
            .expect("normalized destination");
        source_files::posix_directory_names(client, parent)?
            .iter()
            .any(|entry| entry == name)
    } else {
        source_files::literal_directory(client, parent)?;
        crate::native_directory::metadata(Path::new(destination))?.is_some()
    };
    if exists {
        source_files::literal_directory(client, destination)?;
    }
    Ok(())
}

/// Interprets an absolute clone destination only in the owning source's path namespace.
fn clone_paths(source: &Source, path: &str) -> io::Result<(String, String)> {
    if path.contains(['\r', '\n', '\0']) {
        return Err(invalid(
            "Choose an absolute destination path in the selected source.",
        ));
    }
    let invalid_parent = || invalid("Choose a project folder below an existing parent directory.");
    if source.is_remote() {
        let destination = normalize_posix(path)?;
        let (parent, name) = destination.rsplit_once('/').ok_or_else(invalid_parent)?;
        if name.is_empty() {
            return Err(invalid_parent());
        }
        let parent = if parent.is_empty() {
            "/".into()
        } else {
            parent.into()
        };
        return Ok((destination, parent));
    }
    let destination = crate::native_git_worktrees::lexical_absolute(Path::new(path))?;
    let parent = Path::new(&destination)
        .parent()
        .ok_or_else(invalid_parent)?;
    let parent = crate::native_git_worktrees::lexical_absolute(parent)?;
    Ok((destination, parent))
}

/// Publishes the persisted project through the existing desktop events.
fn publish_opened(context: &Context, project: Value) -> io::Result<Value> {
    context.emit(json!({"type": "projects.updated", "projects": application_catalog::projects(&context.cache)?}))?;
    context.emit(json!({"type": "project.opened", "project": project}))?;
    Ok(project)
}

/// Verifies a new directory in its source before recording the project and primary workspace.
fn register(
    context: &Context,
    path: &str,
    requested: Option<&str>,
    create: bool,
) -> io::Result<Value> {
    let source = Source::select(&context.cache, requested, &context.settings)?;
    let _guard = source_guard(context, &source.id, false)?;
    let mut database = native_profile::write_connection(&context.cache)?;
    source.verify_current(&database)?;
    let path = if source.is_remote() {
        let path = normalize_posix(path)?;
        let client = context.connect(Some(&source.id), false, false, false)?;
        source.verify_current(&database)?;
        if create {
            let parent = path.rsplit_once('/').map_or("/", |(parent, _)| parent);
            source_files::require_directory(&client, if parent.is_empty() { "/" } else { parent })?;
            source_files::ensure_posix_directory(&client, &path)?;
        } else {
            source_files::require_directory(&client, &path)?;
        }
        path
    } else if source.has_local_access() {
        local_directory(path, create)?
    } else {
        return Err(invalid(
            "This Codex source requires the desktop compatibility backend.",
        ));
    };
    let project = persist_project(context, &mut database, &source, &path)?;
    if source.is_remote() {
        crate::native_runtime::report_source_ready(context, &Source::list(&context.cache)?)?;
    }
    Ok(project)
}

/// Rechecks the source inside the writer transaction before registering the new checkout.
fn persist_project(
    context: &Context,
    database: &mut Connection,
    source: &Source,
    path: &str,
) -> io::Result<Value> {
    let tx = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    source.verify_current(&tx)?;
    persist(&tx, source, path)?;
    tx.commit().map_err(io::Error::other)?;
    native_profile::project(&context.cache, Some(&source.id), path)
}

/// Performs host filesystem operations after explicit source access has been established.
fn local_directory(path: &str, create: bool) -> io::Result<String> {
    let target = Path::new(path);
    if !target.is_absolute() {
        return Err(invalid("Choose an absolute project directory."));
    }
    if create && !target.exists() {
        let parent = target
            .parent()
            .ok_or_else(|| invalid("Expected a parent directory."))?;
        crate::native_git_worktrees::literal_directory(parent)?;
        fs::create_dir(target)?;
    }
    crate::native_git_worktrees::literal_directory(target)?;
    crate::native_git_worktrees::native_path(target)
}

/// Keeps project and primary workspace ownership together in the caller's writer transaction.
pub(crate) fn persist(db: &Connection, source: &Source, path: &str) -> io::Result<()> {
    let name = if source.is_remote() {
        path.rsplit('/').find(|part| !part.is_empty())
    } else {
        native_profile::path_name(path)
    }
    .unwrap_or(path);
    let owner = db
        .query_row(
            "SELECT id, kind, source_id FROM projects WHERE source_key = ? AND path = ?",
            params![source.id, path],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(io::Error::other)?;
    let project = match owner {
        Some((id, kind, owner)) if kind == "project" && owner.as_deref() == Some(&source.id) => id,
        Some((_, _, owner)) if owner.as_deref() != Some(&source.id) => {
            return Err(invalid(
                "The project path has a disconnected source association.",
            ));
        }
        Some(_) => return Err(invalid("This directory already belongs to a discussion.")),
        None => {
            let id = Uuid::new_v4().to_string();
            db.execute("INSERT INTO projects (id,source_id,source_key,path,default_name,created_at,updated_at,last_seen_at)
                VALUES (?1,?2,?2,?3,?4,strftime('%Y-%m-%dT%H:%M:%fZ','now'),
                strftime('%Y-%m-%dT%H:%M:%fZ','now'),strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                params![id, source.id, path, name]).map_err(io::Error::other)?;
            id
        }
    };
    db.execute(
        "INSERT INTO project_workspaces (id,project_id,source_id,source_key,path,is_primary)
        SELECT ?1,?2,?3,?3,?4,1 WHERE NOT EXISTS (SELECT 1 FROM project_workspaces
            WHERE project_id = ?2 AND is_primary = 1 AND removed_at IS NULL)",
        params![Uuid::new_v4().to_string(), project, source.id, path],
    )
    .map_err(io::Error::other)?;
    Ok(())
}
