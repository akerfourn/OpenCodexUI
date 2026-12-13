use std::io;

use rusqlite::params;
use serde_json::Value;

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_profile::string;
use crate::native_runtime::{Context, required};
use crate::source_paths::SourcePaths;
use crate::{cache_profile, native_workspace};

/// Resolves an available source-owned checkout before running a filesystem tool.
pub(crate) fn checkout(context: &Context, request: &Value) -> io::Result<(String, Source)> {
    let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
    let workspace_id = match &request["workspaceId"] {
        Value::Null => None,
        value => Some(string(value).ok_or_else(|| invalid("Expected a workspace identity."))?),
    };
    let workspace = workspace_id
        .map(|id| native_workspace::snapshot(&database, id))
        .transpose()?;
    let hinted_source = string(&request["sourceId"]);
    let source_id = match &workspace {
        Some(workspace) => required(workspace, "sourceId")?,
        None => required(request, "sourceId")?,
    };
    if hinted_source.is_some_and(|id| id != source_id) {
        return Err(invalid("Requested source does not own this checkout."));
    }
    let owner = Source::select(&context.cache, Some(source_id), &context.settings)?;
    let paths = SourcePaths::for_kind(&owner.kind)?;
    let requested = required(request, "projectPath")?;
    let path = match &workspace {
        Some(workspace) => required(workspace, "path")?,
        None => requested,
    };
    paths.validate(requested)?;
    if !paths.contains(path, requested)? || !paths.contains(requested, path)? {
        return Err(invalid("Requested path does not match the workspace."));
    }
    let project = string(&request["projectId"]);
    let owned: bool = database
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM project_workspaces w JOIN projects p ON p.id=w.project_id
             WHERE w.source_id=?1 AND p.source_id=w.source_id AND w.path=?2 AND w.removed_at IS NULL
             AND p.kind='project' AND (?3 IS NULL OR w.id=?3) AND (?4 IS NULL OR p.id=?4)
             AND NOT EXISTS(SELECT 1 FROM workspace_moves m WHERE m.workspace_id=w.id
                 OR (m.primary_snapshot IS NOT NULL AND m.project_id=p.id))
             AND NOT EXISTS(SELECT 1 FROM workspace_removals r WHERE r.workspace_id=w.id))
             OR (?3 IS NULL AND EXISTS (SELECT 1 FROM projects p
             WHERE p.source_id=?1 AND p.path=?2 AND p.kind='project' AND (?4 IS NULL OR p.id=?4)
             AND NOT EXISTS(SELECT 1 FROM project_workspaces w WHERE w.project_id=p.id AND w.path=p.path)))",
            params![source_id, path, workspace_id, project],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if !owned {
        return Err(invalid(
            "The checkout does not belong to this source or has pending maintenance.",
        ));
    }
    Ok((path.to_owned(), owner))
}
