use std::path::Path;
use std::{fs, io};

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_catalog::{self, Source};
use crate::application_wire::invalid;
use crate::native_profile::{self, string};
use crate::native_runtime::{Context, required};

/// Opens a project, registering a local directory and its primary workspace together.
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

/// Registers only native paths and never rewrites another project's ownership.
fn register(
    context: &Context,
    path: &str,
    requested: Option<&str>,
    create: bool,
) -> io::Result<Value> {
    let source = Source::select(&context.cache, requested, &context.settings)?;
    if source.kind != "local" {
        return Err(invalid("Project registration requires a local source."));
    }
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
    let path = crate::native_git_worktrees::native_path(target)?;
    let name = native_profile::path_name(&path).unwrap_or(&path);
    let mut database = native_profile::write_connection(&context.cache)?;
    let transaction = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let owner = transaction
        .query_row(
            "SELECT id, kind FROM projects WHERE source_key = ? AND path = ?",
            params![source.id, path],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(io::Error::other)?;
    let project = match owner {
        Some((id, kind)) if kind == "project" => id,
        Some(_) => return Err(invalid("This directory already belongs to a discussion.")),
        None => {
            let id = Uuid::new_v4().to_string();
            transaction.execute("INSERT INTO projects (id,source_id,source_key,path,default_name,created_at,updated_at,last_seen_at)
                VALUES (?1,?2,?2,?3,?4,strftime('%Y-%m-%dT%H:%M:%fZ','now'),
                strftime('%Y-%m-%dT%H:%M:%fZ','now'),strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                params![id, source.id, path, name]).map_err(io::Error::other)?;
            id
        }
    };
    transaction
        .execute(
            "INSERT INTO project_workspaces (id,project_id,source_id,source_key,path,is_primary)
        SELECT ?1,?2,?3,?3,?4,1 WHERE NOT EXISTS (SELECT 1 FROM project_workspaces
            WHERE project_id = ?2 AND is_primary = 1 AND removed_at IS NULL)",
            params![Uuid::new_v4().to_string(), project, source.id, path],
        )
        .map_err(io::Error::other)?;
    transaction.commit().map_err(io::Error::other)?;
    native_profile::project(&context.cache, Some(&source.id), &path)
}
