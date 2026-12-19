use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::cache_queue::CacheError;
use crate::project_commands;
use crate::project_tasks::trim;

const MISSING: &str = "Command group no longer exists. Refresh the panel.";
const DUPLICATE: &str = "A command group with this name already exists.";

/// Owns command group names and memberships within one project.
pub(crate) enum Operation {
    List,
    Create,
    Rename,
    Delete,
    Assign,
}

impl Operation {
    /// Uses the existing group routes, including groups without any commands.
    pub fn for_request(method: &str) -> Option<Self> {
        match method {
            "projectCommands.groups.list" => Some(Self::List),
            "projectCommands.groups.create" => Some(Self::Create),
            "projectCommands.groups.rename" => Some(Self::Rename),
            "projectCommands.groups.delete" => Some(Self::Delete),
            "projectCommands.groups.assign" => Some(Self::Assign),
            _ => None,
        }
    }

    /// Returns the existing storage error for group operations without SQLite.
    pub fn without_cache(&self) -> Result<Value, CacheError> {
        Err(CacheError::Invalid(
            "Command groups require persistent storage.",
        ))
    }

    /// Updates a group and its memberships together on the cache writer.
    pub fn execute(self, database: &mut Connection, request: &Value) -> Result<Value, CacheError> {
        let project = request["projectId"]
            .as_str()
            .ok_or(CacheError::Invalid("Project id is required."))?;
        if matches!(self, Self::List) {
            return Ok(json!(list(database, project)?));
        }
        let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = if matches!(self, Self::Assign) {
            json!(assign(&transaction, project, request)?)
        } else {
            match self {
                Self::Create => create(&transaction, project, name(&request["name"])?)?,
                Self::Rename => rename(
                    &transaction,
                    project,
                    name(&request["name"])?,
                    name(&request["newName"])?,
                )?,
                Self::Delete => delete(&transaction, project, name(&request["name"])?)?,
                _ => unreachable!(),
            }
            json!(list(&transaction, project)?)
        };
        transaction.commit()?;
        Ok(result)
    }
}

/// Lists empty and populated groups in their persisted order.
fn list(database: &Connection, project: &str) -> rusqlite::Result<Vec<String>> {
    database
        .prepare(
            "SELECT name FROM project_command_groups WHERE project_id=?1 ORDER BY sort_order,name",
        )?
        .query_map([project], |row| row.get(0))?
        .collect()
}

/// Validates renderer-supplied names before any group mutation.
fn name(value: &Value) -> Result<&str, CacheError> {
    value
        .as_str()
        .map(trim)
        .filter(|name| (1..=100).contains(&name.encode_utf16().count()))
        .ok_or(CacheError::Invalid(
            "Command group name must contain 1 to 100 characters.",
        ))
}

/// Checks a group only in the project that owns the request.
fn exists(database: &Connection, project: &str, group: &str) -> rusqlite::Result<bool> {
    database.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_command_groups WHERE project_id=?1 AND name=?2)",
        params![project, group],
        |row| row.get(0),
    )
}

/// Appends an empty group without creating a placeholder command.
fn create(database: &Connection, project: &str, group: &str) -> Result<(), CacheError> {
    if exists(database, project, group)? {
        return Err(CacheError::Invalid(DUPLICATE));
    }
    database.execute(
        "INSERT INTO project_command_groups (project_id,name,sort_order)
         VALUES (?1,?2,(SELECT COALESCE(MAX(sort_order),-1)+1 FROM project_command_groups WHERE project_id=?1))",
        params![project, group],
    )?;
    Ok(())
}

/// Renames the group and keeps its commands and order together.
fn rename(database: &Connection, project: &str, group: &str, next: &str) -> Result<(), CacheError> {
    if !exists(database, project, group)? {
        return Err(CacheError::Invalid(MISSING));
    }
    if group == next {
        return Ok(());
    }
    if exists(database, project, next)? {
        return Err(CacheError::Invalid(DUPLICATE));
    }
    database.execute(
        "UPDATE project_command_groups SET name=?1 WHERE project_id=?2 AND name=?3",
        params![next, project, group],
    )?;
    database.execute(
        "UPDATE project_commands SET group_name=?1,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE project_id=?2 AND group_name=?3",
        params![next, project, group],
    )?;
    Ok(())
}

/// Clears association with the group and preserves the command records.
fn delete(database: &Connection, project: &str, group: &str) -> rusqlite::Result<()> {
    database.execute(
        "UPDATE project_commands SET group_name=NULL,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE project_id=?1 AND group_name=?2", params![project,group],
    )?;
    database.execute(
        "DELETE FROM project_command_groups WHERE project_id=?1 AND name=?2",
        params![project, group],
    )?;
    Ok(())
}

/// Assigns the selected command only when both records still belong to this project.
fn assign(
    database: &Connection,
    project: &str,
    request: &Value,
) -> Result<project_commands::Command, CacheError> {
    let id = request["commandId"]
        .as_str()
        .ok_or(CacheError::Invalid("Command id is required."))?;
    let target = match request.get("name") {
        Some(Value::Null) => None,
        Some(value) => Some(name(value)?),
        None => {
            return Err(CacheError::Invalid(
                "Expected a command group name or null.",
            ));
        }
    };
    if let Some(target) = target
        && !exists(database, project, target)?
    {
        return Err(CacheError::Invalid(MISSING));
    }
    let changed = database.execute(
        "UPDATE project_commands SET group_name=?1,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE project_id=?2 AND id=?3",
        params![target, project, id],
    )?;
    if changed != 1 {
        return Err(CacheError::Invalid(
            "Command does not belong to this project.",
        ));
    }
    project_commands::read(database, id)
}
