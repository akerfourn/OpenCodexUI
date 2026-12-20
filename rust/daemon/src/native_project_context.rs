use std::io;

use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::application_catalog::project_by_id;
use crate::application_wire::invalid;
use crate::native_profile::write_connection;
use crate::native_runtime::{Connected, Context, required};
use crate::native_workspace::{self, Workspace};
use crate::native_worktree_activity::source_guard;
use crate::native_worktree_permissions::{is_managed_for, isolated_profile, workspace_profile_id};
use crate::project_context_config::{self, Profile};
use crate::{project_config_file, project_preferences};

struct Target {
    project: Value,
    source: String,
    path: String,
    workspace: Option<Workspace>,
}

impl Target {
    /// Resolves the selected worktree and the preferences belonging to its project.
    fn read(database: &Connection, request: &Value) -> io::Result<Self> {
        let project_id = required(request, "projectId")?;
        let project = project_by_id(database, project_id)
            .map_err(io::Error::other)?
            .ok_or_else(|| invalid("Project not found."))?;
        let source = project["sourceId"]
            .as_str()
            .ok_or_else(|| {
                invalid("Cannot synchronize context folders for a project without a Codex source.")
            })?
            .to_owned();
        let root = required(&project, "path")?;
        let workspace_id = match &request["workspaceId"] {
            Value::Null => None,
            _ => Some(required(request, "workspaceId")?),
        };
        let has_workspace = workspace_id.is_some() || database.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_workspaces WHERE project_id=?1 AND is_primary=1)",
            [project_id], |row| row.get::<_, bool>(0),
        ).map_err(io::Error::other)?;
        let workspace = has_workspace
            .then(|| {
                native_workspace::execution(
                    database,
                    &source,
                    workspace_id.is_none().then_some(root),
                    workspace_id,
                    None,
                )
            })
            .transpose()?;
        if workspace
            .as_ref()
            .is_some_and(|workspace| workspace.project_id != project_id)
        {
            return Err(invalid("The workspace no longer belongs to this project."));
        }
        let path = workspace
            .as_ref()
            .map_or_else(|| root.to_owned(), |workspace| workspace.path.clone());
        Ok(Self {
            project,
            source,
            path,
            workspace,
        })
    }

    /// Revalidates the workspace and saved context without discarding unrelated preference edits.
    fn verify(&self, database: &Connection, request: &Value) -> io::Result<Self> {
        let current = Self::read(database, request)?;
        if current.source != self.source
            || current.path != self.path
            || current.workspace.as_ref().map(|workspace| &workspace.id)
                != self.workspace.as_ref().map(|workspace| &workspace.id)
            || current.project["preferences"]["context"] != self.project["preferences"]["context"]
        {
            return Err(invalid(
                "The checkout or its context preferences changed during synchronization.",
            ));
        }
        Ok(current)
    }

    /// Uses isolated profiles for alternate worktrees and previously relocated primaries.
    fn policy(&self, client: &Connected<'_>, config: &str) -> io::Result<(String, Profile)> {
        let preferences = &self.project["preferences"]["context"];
        let current = project_context_config::selected_profile(config)?;
        if let Some(workspace) = &self.workspace {
            let managed = current
                .as_deref()
                .filter(|id| is_managed_for(id, &workspace.id));
            if workspace.primary_path.is_some()
                || !workspace.path_aliases.is_empty()
                || managed.is_some()
            {
                let id = managed
                    .map(str::to_owned)
                    .map_or_else(|| workspace_profile_id(&workspace.id), Ok)?;
                return Ok((id, isolated_profile(client, workspace, None)?));
            }
        }
        let profile = Profile::from_preferences(client.paths, &self.path, preferences, false, &[])?;
        Ok((
            project_context_config::profile_id(preferences).into(),
            profile,
        ))
    }
}

/// Synchronizes project context in the source filesystem while preserving user-managed config.
pub(crate) fn sync(context: &Context, request: &Value) -> io::Result<Value> {
    let mut database = write_connection(&context.cache)?;
    let target = Target::read(&database, request)?;
    let _source_guard = source_guard(context, &target.source, false)?;
    let client = context.connect(Some(&target.source), false, false, false)?;
    let _config_guard = client.project_config_guard(&target.path)?;
    client.verify_current(&database)?;
    target.verify(&database, request)?;
    let before = project_config_file::read(&client, &target.path)?;
    let config = before.as_deref().unwrap_or_default();
    let (id, policy) = target.policy(&client, config)?;
    let next = policy.replace(config, &id, &target.path)?;
    if next != config {
        project_config_file::write(&client, &target.path, before.as_deref(), &next)?;
    }
    if project_config_file::read(&client, &target.path)?.as_deref() != Some(&next) {
        return Err(invalid(
            "The source config changed before synchronization could be confirmed.",
        ));
    }
    let transaction = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    client.verify_current(&transaction)?;
    let current = target.verify(&transaction, request)?;
    if current
        .workspace
        .as_ref()
        .is_some_and(|workspace| workspace.primary_path.is_some())
    {
        return Ok(current.project);
    }
    let project = persist(&transaction, &current.project)?;
    transaction.commit().map_err(io::Error::other)?;
    Ok(project)
}

/// Marks the synchronized project context while retaining the latest unrelated settings.
fn persist(database: &Connection, project: &Value) -> io::Result<Value> {
    let id = required(project, "id")?;
    let date: String = database
        .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
            row.get(0)
        })
        .map_err(io::Error::other)?;
    let previous = &project["preferences"];
    let profile = project_context_config::profile_id(&previous["context"]);
    let patch = json!({"context":{"permissionsProfileId":profile,"lastSyncedAt":date}});
    let updated = project_preferences::merge(previous, patch.as_object().expect("context patch"));
    database
        .execute(
            "UPDATE projects SET preferences_json=?1,updated_at=?2 WHERE id=?3",
            params![project_preferences::serialize(&updated), date, id],
        )
        .map_err(io::Error::other)?;
    project_by_id(database, id)
        .map_err(io::Error::other)?
        .ok_or_else(|| invalid("Project disappeared while synchronizing context folders."))
}
