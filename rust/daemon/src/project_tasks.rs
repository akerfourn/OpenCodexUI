use std::fmt;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

/// Application operations served by the SQLite task repository.
pub(crate) enum Operation {
    List,
    Create,
    Update,
    Delete,
}

impl Operation {
    /// Selects only the existing project task requests.
    pub fn for_request(request_type: &str) -> Option<Self> {
        match request_type {
            "projectTasks.list" => Some(Self::List),
            "projectTasks.create" => Some(Self::Create),
            "projectTasks.update" => Some(Self::Update),
            "projectTasks.delete" => Some(Self::Delete),
            _ => None,
        }
    }

    /// Preserves the old behavior when the application cannot open its cache.
    pub fn without_cache(&self) -> Result<Value, TaskError> {
        if matches!(self, Self::List) {
            Ok(json!([]))
        } else {
            Err(TaskError::Invalid("Project tasks require the local cache."))
        }
    }

    /// Executes one task request on a connection with foreign keys enabled.
    pub fn execute(self, database: &mut Connection, request: &Value) -> Result<Value, TaskError> {
        match self {
            Self::List => {
                let project_id = string(request, "projectId", "Project id is required.")?;
                list(database, project_id)
            }
            Self::Create => create(database, request),
            Self::Update => update(database, request),
            Self::Delete => {
                let task_id = string(request, "taskId", "Task id is required.")?;
                database.execute("DELETE FROM project_tasks WHERE id = ?1", [task_id])?;
                Ok(json!({ "ok": true }))
            }
        }
    }
}

/// Preserves validation messages and errors returned by SQLite.
#[derive(Debug)]
pub(crate) enum TaskError {
    Invalid(&'static str),
    Sqlite(rusqlite::Error),
}

impl fmt::Display for TaskError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => output.write_str(message),
            Self::Sqlite(error) => error.fmt(output),
        }
    }
}

impl From<rusqlite::Error> for TaskError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

struct Task {
    id: String,
    project_id: String,
    title: String,
    description: String,
    status: String,
    created_at: String,
    updated_at: String,
}

impl Task {
    /// Reads the existing task columns without altering historical values.
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            project_id: row.get(1)?,
            title: row.get(2)?,
            description: row.get(3)?,
            status: row.get(4)?,
            created_at: row.get(5)?,
            updated_at: row.get(6)?,
        })
    }

    /// Returns the task shape expected by the project stores.
    fn into_response(self) -> Value {
        json!({
            "id": self.id, "projectId": self.project_id, "title": self.title,
            "description": self.description, "status": self.status,
            "createdAt": self.created_at, "updatedAt": self.updated_at,
        })
    }
}

struct TaskFields<'a> {
    title: &'a str,
    description: &'a str,
    status: &'a str,
}

impl<'a> TaskFields<'a> {
    /// Trims text and accepts the same statuses as the legacy task repository.
    fn validate(title: &'a str, description: &'a str, status: &'a str) -> Result<Self, TaskError> {
        let title = trim(title);
        if title.is_empty() {
            return Err(TaskError::Invalid("Task title is required."));
        }
        if !matches!(status, "todo" | "inProgress" | "toValidate" | "done") {
            return Err(TaskError::Invalid("Task status is invalid."));
        }
        Ok(Self {
            title,
            description: trim(description),
            status,
        })
    }
}

/// Lists tasks in the project panel's existing order.
fn list(database: &Connection, project_id: &str) -> Result<Value, TaskError> {
    let mut statement = database.prepare(
        "SELECT id, project_id, title, description, status, created_at, updated_at
         FROM project_tasks
         WHERE project_id = ?1
         ORDER BY CASE status
             WHEN 'inProgress' THEN 0
             WHEN 'toValidate' THEN 1
             WHEN 'todo' THEN 2
             WHEN 'done' THEN 3
             ELSE 4
         END, updated_at DESC, title ASC",
    )?;
    let tasks = statement
        .query_map([project_id], Task::from_row)?
        .map(|task| task.map(Task::into_response))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Value::Array(tasks))
}

/// Creates one task and reads it before releasing the transaction.
fn create(database: &mut Connection, request: &Value) -> Result<Value, TaskError> {
    let project_id = trim(string(request, "projectId", "Project id is required.")?);
    if project_id.is_empty() {
        return Err(TaskError::Invalid("Project id is required."));
    }
    let task = TaskFields::validate(
        string(request, "title", "Task title is required.")?,
        string(request, "description", "Task description must be text.")?,
        string(request, "status", "Task status is invalid.")?,
    )?;
    let task_id = Uuid::new_v4().to_string();
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "INSERT INTO project_tasks (id, project_id, title, description, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
        params![task_id, project_id, task.title, task.description, task.status],
    )?;
    let saved = read(&transaction, &task_id)?;
    transaction.commit()?;
    Ok(saved.into_response())
}

/// Acquires the write reservation before reading so a concurrent writer cannot lose a field.
fn update(database: &mut Connection, request: &Value) -> Result<Value, TaskError> {
    let task_id = string(request, "taskId", "Task id is required.")?;
    let patch = &request["patch"];
    if !patch.is_object() {
        return Err(TaskError::Invalid("Task update requires a patch object."));
    }
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = read(&transaction, task_id)?;
    let task = TaskFields::validate(
        patch_string(patch, "title", &current.title, "Task title must be text.")?,
        patch_string(
            patch,
            "description",
            &current.description,
            "Task description must be text.",
        )?,
        patch_string(patch, "status", &current.status, "Task status is invalid.")?,
    )?;
    transaction.execute(
        "UPDATE project_tasks
         SET title = ?2, description = ?3, status = ?4, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ?1",
        params![task_id, task.title, task.description, task.status],
    )?;
    let saved = read(&transaction, task_id)?;
    transaction.commit()?;
    Ok(saved.into_response())
}

/// Reads the task while the caller still owns its transaction.
fn read(database: &Connection, task_id: &str) -> Result<Task, TaskError> {
    database
        .query_row(
            "SELECT id, project_id, title, description, status, created_at, updated_at
             FROM project_tasks WHERE id = ?1",
            [task_id],
            Task::from_row,
        )
        .optional()?
        .ok_or(TaskError::Invalid("Project task not found."))
}

/// Validates a required text field from the application request.
fn string<'a>(request: &'a Value, key: &str, message: &'static str) -> Result<&'a str, TaskError> {
    request[key].as_str().ok_or(TaskError::Invalid(message))
}

/// Treats omitted and null fields as unchanged, matching the legacy patch behavior.
fn patch_string<'a>(
    patch: &'a Value,
    key: &str,
    current: &'a str,
    message: &'static str,
) -> Result<&'a str, TaskError> {
    if patch[key].is_null() {
        Ok(current)
    } else {
        string(patch, key, message)
    }
}

/// Trims the same whitespace as JavaScript's String.trim.
fn trim(value: &str) -> &str {
    value.trim_matches(|character: char| {
        character == '\u{feff}' || (character != '\u{85}' && character.is_whitespace())
    })
}
