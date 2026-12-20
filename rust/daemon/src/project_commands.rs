use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::cache_queue::CacheError;
use crate::project_tasks::trim;

const COLUMNS: &str =
    "SELECT id,project_id,name,command,execution_mode,persist_logs,group_name,is_favorite,
            COALESCE(sort_order,0),created_at,updated_at FROM project_commands";

/// Edits command definitions on the ordered cache writer.
pub(crate) enum Operation {
    List,
    Create,
    Update,
    Delete,
    Reorder,
}

impl Operation {
    /// Matches persistent command actions, leaving source execution to the native runtime.
    pub fn for_request(method: &str) -> Option<Self> {
        match method {
            "projectCommands.list" => Some(Self::List),
            "projectCommands.create" => Some(Self::Create),
            "projectCommands.update" => Some(Self::Update),
            "projectCommands.delete" => Some(Self::Delete),
            "projectCommands.reorder" => Some(Self::Reorder),
            _ => None,
        }
    }

    /// Preserves the cache dependency of command definitions.
    pub fn without_cache(&self) -> Result<Value, CacheError> {
        Err(CacheError::Invalid(
            "Project commands require the local cache.",
        ))
    }

    /// Reads and edits commands with the same shape used for workspace preparation.
    pub fn execute(self, database: &mut Connection, request: &Value) -> Result<Value, CacheError> {
        if matches!(self, Self::List) {
            return Ok(json!(list(
                database,
                text(request, "projectId", "Project id is required.")?
            )?));
        }
        let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = match self {
            Self::Create => json!(create(&transaction, request)?),
            Self::Update => json!(update(&transaction, request)?),
            Self::Delete => {
                let id = text(request, "commandId", "Command id is required.")?;
                transaction.execute("DELETE FROM project_commands WHERE id=?1", [id])?;
                json!({"ok":true})
            }
            Self::Reorder => json!(reorder(&transaction, request)?),
            Self::List => unreachable!(),
        };
        transaction.commit()?;
        Ok(result)
    }
}

/// A saved command with explicit project identity and its review timestamp.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Command {
    pub id: String,
    pub project_id: String,
    name: String,
    pub command: String,
    pub execution_mode: String,
    pub persist_logs: bool,
    group_name: Option<String>,
    is_favorite: bool,
    sort_order: i64,
    created_at: String,
    updated_at: String,
}

impl Command {
    /// Projects current and historical rows to the same desktop command definition.
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            project_id: row.get(1)?,
            name: row.get(2)?,
            command: row.get(3)?,
            execution_mode: row.get(4)?,
            persist_logs: row.get(5)?,
            group_name: row.get(6)?,
            is_favorite: row.get(7)?,
            sort_order: row.get(8)?,
            created_at: row.get(9)?,
            updated_at: row.get(10)?,
        })
    }
}

/// Reads one definition without assuming that it belongs to the active project.
pub(crate) fn read(database: &Connection, id: &str) -> Result<Command, CacheError> {
    database
        .query_row(&format!("{COLUMNS} WHERE id=?1"), [id], Command::from_row)
        .optional()?
        .ok_or(CacheError::Invalid("Project command not found."))
}

/// Lists existing commands in their saved order, including commands from older profiles.
fn list(database: &Connection, project: &str) -> rusqlite::Result<Vec<Command>> {
    let mut statement = database.prepare(&format!(
        "{COLUMNS} WHERE project_id=?1 ORDER BY sort_order ASC,created_at ASC,name ASC,id ASC"
    ))?;
    statement.query_map([project], Command::from_row)?.collect()
}

struct Fields<'a> {
    name: &'a str,
    command: &'a str,
    mode: &'a str,
    persist_logs: bool,
    group: Option<&'a str>,
    favorite: bool,
}

impl<'a> Fields<'a> {
    /// Validates editable fields before the command can be saved or launched.
    fn parse(value: &'a Value) -> Result<Self, CacheError> {
        let name = text(value, "name", "Command name is required.")?;
        let command = text(value, "command", "Command is required.")?;
        if command.contains('\0') {
            return Err(CacheError::Invalid(
                "The command contains a null character.",
            ));
        }
        let mode = value["executionMode"]
            .as_str()
            .filter(|value| matches!(*value, "project" | "workspace" | "parallel"))
            .ok_or(CacheError::Invalid("Invalid command execution mode."))?;
        let group = match &value["groupName"] {
            Value::Null => None,
            Value::String(name) if name.encode_utf16().count() <= 100 => {
                Some(trim(name)).filter(|name| !name.is_empty())
            }
            _ => {
                return Err(CacheError::Invalid(
                    "Command group must be at most 100 characters.",
                ));
            }
        };
        let favorite = value
            .get("isFavorite")
            .map(|value| {
                value
                    .as_bool()
                    .ok_or(CacheError::Invalid("Invalid command favorite flag."))
            })
            .transpose()?
            .unwrap_or(false);
        let persist_logs = value["persistLogs"]
            .as_bool()
            .ok_or(CacheError::Invalid("Invalid command log setting."))?;
        Ok(Self {
            name,
            command,
            mode,
            persist_logs,
            group,
            favorite,
        })
    }
}

/// Appends a definition without racing another writer for the same project order.
fn create(database: &Connection, request: &Value) -> Result<Command, CacheError> {
    let project = text(request, "projectId", "Project id is required.")?;
    let fields = Fields::parse(request)?;
    let id = Uuid::new_v4().to_string();
    database.execute(
        "INSERT INTO project_commands(id,project_id,name,command,execution_mode,allow_parallel,
         persist_logs,group_name,is_favorite,sort_order,created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,
         (SELECT COALESCE(MAX(sort_order),-1)+1 FROM project_commands WHERE project_id=?2),
         strftime('%Y-%m-%dT%H:%M:%fZ','now'),strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        params![
            id,
            project,
            fields.name,
            fields.command,
            fields.mode,
            fields.mode == "parallel",
            fields.persist_logs,
            fields.group,
            fields.favorite
        ],
    )?;
    read(database, &id)
}

/// Merges with the latest definition while keeping its project and sort identity fixed.
fn update(database: &Connection, request: &Value) -> Result<Command, CacheError> {
    let id = text(request, "commandId", "Command id is required.")?;
    let patch = request["patch"]
        .as_object()
        .ok_or(CacheError::Invalid("Invalid command patch."))?;
    let mut current = json!(read(database, id)?);
    for (field, value) in patch {
        if !value.is_null() || field == "groupName" {
            current[field] = value.clone();
        }
    }
    let fields = Fields::parse(&current)?;
    database.execute(
        "UPDATE project_commands SET name=?1,command=?2,execution_mode=?3,allow_parallel=?4,
         persist_logs=?5,group_name=?6,is_favorite=?7,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE id=?8",
        params![fields.name,fields.command,fields.mode,fields.mode=="parallel",
            fields.persist_logs,fields.group,fields.favorite,id],
    )?;
    read(database, id)
}

/// Reorders only this project's current commands, retaining omitted entries in their prior order.
fn reorder(database: &Connection, request: &Value) -> Result<Vec<Command>, CacheError> {
    let project = text(request, "projectId", "Project id is required.")?;
    let requested = request["commandIds"]
        .as_array()
        .ok_or(CacheError::Invalid("Expected command identities."))?;
    let current = list(database, project)?;
    let mut remaining = current
        .iter()
        .map(|command| command.id.as_str())
        .collect::<BTreeSet<_>>();
    let mut next = Vec::with_capacity(current.len());
    for id in requested {
        let id = id
            .as_str()
            .ok_or(CacheError::Invalid("Expected a command identity."))?;
        if remaining.remove(id) {
            next.push(id);
        }
    }
    next.extend(current.iter().filter_map(|command| {
        let id = command.id.as_str();
        remaining.contains(id).then_some(id)
    }));
    let date: String =
        database.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
            row.get(0)
        })?;
    let mut update = database.prepare(
        "UPDATE project_commands SET sort_order=?1,updated_at=?2 WHERE project_id=?3 AND id=?4",
    )?;
    for (index, id) in next.into_iter().enumerate() {
        update.execute(params![index as i64, date, project, id])?;
    }
    Ok(list(database, project)?)
}

/// Trims required text the same way as the legacy command repository.
fn text<'a>(request: &'a Value, key: &str, message: &'static str) -> Result<&'a str, CacheError> {
    request[key]
        .as_str()
        .map(trim)
        .filter(|value| !value.is_empty())
        .ok_or(CacheError::Invalid(message))
}
