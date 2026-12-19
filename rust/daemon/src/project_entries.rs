use std::io;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::application_catalog::{project_by_id, read_projects};
use crate::cache_queue::CacheError;
use crate::native_worktree_activity::source_cache_guard;
use crate::project_preferences;
use crate::project_tasks::trim;

/// Handles local catalogue changes on the ordered cache writer.
pub(crate) enum Operation {
    SetHidden,
    SetDisplayName,
    UpdatePreferences,
    Delete,
}

impl Operation {
    /// Matches the catalogue mutation requests shared by the desktop and legacy backend.
    pub fn for_request(method: &str) -> Option<Self> {
        match method {
            "projects.setHidden" => Some(Self::SetHidden),
            "projects.displayName.update" => Some(Self::SetDisplayName),
            "projects.preferences.update" => Some(Self::UpdatePreferences),
            "projects.delete" => Some(Self::Delete),
            _ => None,
        }
    }

    /// Keeps the established response when no local project catalogue is available.
    pub fn without_cache(&self) -> Result<Value, CacheError> {
        match self {
            Self::SetHidden | Self::Delete => Ok(result(json!({"ok":true}), Value::Null)),
            Self::SetDisplayName => Err(CacheError::Invalid(
                "Project display name storage is unavailable.",
            )),
            Self::UpdatePreferences => Err(CacheError::Invalid(
                "Project preferences storage is unavailable.",
            )),
        }
    }

    /// Captures the reply and updated catalogue in the same writer transaction.
    pub fn execute(
        self,
        cache: &Path,
        database: &mut Connection,
        request: &Value,
    ) -> Result<Value, CacheError> {
        let project = request["projectId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(CacheError::Invalid("Project id is required."))?;
        let owner = if matches!(self, Self::Delete) {
            project_owner(database, project)?
        } else {
            None
        };
        let _guard = owner
            .as_ref()
            .and_then(Option::as_deref)
            .map(|source| source_cache_guard(cache, source, true))
            .transpose()?;
        let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let reply = match self {
            Self::SetHidden => set_hidden(&transaction, project, request)?,
            Self::SetDisplayName => set_name(&transaction, project, request)?,
            Self::UpdatePreferences => update_preferences(&transaction, project, request)?,
            Self::Delete => {
                if project_owner(&transaction, project)? != owner {
                    return Err(CacheError::Invalid(
                        "The project changed. Refresh before deleting it.",
                    ));
                }
                transaction.execute("DELETE FROM projects WHERE id=?1", [project])?;
                json!({"ok":true})
            }
        };
        let projects = read_projects(&transaction)?;
        transaction.commit()?;
        Ok(result(reply, projects))
    }
}

/// Keeps the effect's scope tied to the persisted source or orphan identity.
fn project_owner(database: &Connection, project: &str) -> rusqlite::Result<Option<Option<String>>> {
    database
        .query_row(
            "SELECT source_id FROM projects WHERE id=?1",
            [project],
            |row| row.get(0),
        )
        .optional()
}

/// Updates the existing hidden flag without changing project identity or activity order.
fn set_hidden(database: &Connection, project: &str, request: &Value) -> Result<Value, CacheError> {
    let hidden = request["isHidden"]
        .as_bool()
        .ok_or(CacheError::Invalid("Expected a project visibility flag."))?;
    database.execute(
        "UPDATE projects SET is_hidden=?1, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?2",
        params![hidden, project],
    )?;
    Ok(json!({"ok":true}))
}

/// Updates or resets the user-defined project name.
fn set_name(database: &Connection, project: &str, request: &Value) -> Result<Value, CacheError> {
    let name = match request.get("displayName") {
        Some(Value::String(name)) => Some(trim(name)).filter(|name| !name.is_empty()),
        Some(Value::Null) => None,
        _ => {
            return Err(CacheError::Invalid(
                "Expected a project display name or null.",
            ));
        }
    };
    database.execute(
        "UPDATE projects SET display_name=?1, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?2",
        params![name, project],
    )?;
    require_project(database, project)
}

/// Merges with the current committed preferences so simultaneous patches preserve both changes.
fn update_preferences(
    database: &Connection,
    project: &str,
    request: &Value,
) -> Result<Value, CacheError> {
    let patch = request["patch"]
        .as_object()
        .ok_or(CacheError::Invalid("Invalid project preferences patch."))?;
    if patch
        .get("workspaceRetention")
        .is_some_and(|value| !project_preferences::valid_retention(value))
    {
        return Err(CacheError::Invalid(
            "Workspace retention days must be null or an integer from 1 to 3650.",
        ));
    }
    let stored: Option<String> = database
        .query_row(
            "SELECT preferences_json FROM projects WHERE id=?1",
            [project],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| not_found(project))?;
    let previous = project_preferences::parse(stored.as_deref());
    let preferences = project_preferences::merge(&previous, patch);
    database.execute(
        "UPDATE projects SET preferences_json=?1, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?2",
        params![project_preferences::serialize(&preferences), project],
    )?;
    require_project(database, project)
}

/// Returns the persisted project shape used by the desktop.
fn require_project(database: &Connection, id: &str) -> Result<Value, CacheError> {
    project_by_id(database, id)?.ok_or_else(|| not_found(id))
}

/// Keeps a missing project distinguishable from a missing cache.
fn not_found(id: &str) -> CacheError {
    io::Error::other(format!("Project not found: {id}")).into()
}

/// Carries the catalogue event alongside the existing mutation result.
fn result(reply: Value, projects: Value) -> Value {
    json!({"reply":reply,"projects":projects})
}
