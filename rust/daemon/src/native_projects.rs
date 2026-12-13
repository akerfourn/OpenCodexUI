use std::path::Path;
use std::{fs, io};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_catalog::{self, Source};
use crate::application_wire::invalid;
use crate::native_profile::{self, string};
use crate::native_runtime::{Context, required};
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
    context.emit(json!({"type": "project.opened", "project": project}))?;
    context.emit(json!({"type": "projects.updated", "projects": application_catalog::projects(&context.cache)?}))?;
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
    let _guard = source
        .is_remote()
        .then(|| crate::native_worktree_activity::source_guard(context, &source.id, false))
        .transpose()?;
    let mut database = native_profile::write_connection(&context.cache)?;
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
    } else if source.kind == "local" {
        local_directory(path, create)?
    } else {
        return Err(invalid(
            "This Codex source requires the desktop compatibility backend.",
        ));
    };
    let tx = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    source.verify_current(&tx)?;
    persist(&tx, &source, &path)?;
    tx.commit().map_err(io::Error::other)?;
    if source.is_remote() {
        crate::native_runtime::report_source_ready(context, &Source::list(&context.cache)?)?;
    }
    native_profile::project(&context.cache, Some(&source.id), &path)
}

/// Performs host filesystem operations only for a native local project.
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
