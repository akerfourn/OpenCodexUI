use std::collections::BTreeSet;
use std::io;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::cache_queue::CacheError;

const GOAL_ROW: &str = "SELECT json_object('id', id, 'projectId', project_id, 'name', name, 'objective', objective,
    'tokenBudget', token_budget, 'status', status, 'isArchived', json(CASE is_archived WHEN 1 THEN 'true' ELSE 'false' END),
    'sourceId', source_id, 'threadId', thread_id, 'workspaceId', workspace_id, 'cwd', cwd, 'tokensUsed', tokens_used,
    'timeUsedSeconds', time_used_seconds, 'launchedAt', launched_at, 'pausedAt', paused_at,
    'completedAt', completed_at, 'archivedAt', archived_at, 'lastSyncedAt', last_synced_at,
    'createdAt', created_at, 'updatedAt', updated_at) FROM project_goals";

/// Stores project-wide goal definitions and native execution snapshots in the shared historical schema.
pub(crate) enum Operation {
    List,
    Create,
    Update,
    Execution,
    Archive,
    Unarchive,
    Delete,
}

impl Operation {
    /// Resolves requests made by the project goal catalogue and its execution controller.
    pub fn for_request(method: &str) -> Option<Self> {
        match method {
            "projectGoals.list" => Some(Self::List),
            "projectGoals.create" => Some(Self::Create),
            "projectGoals.update" => Some(Self::Update),
            "projectGoals.execution.update" => Some(Self::Execution),
            "projectGoals.archive" => Some(Self::Archive),
            "projectGoals.unarchive" => Some(Self::Unarchive),
            "projectGoals.delete" => Some(Self::Delete),
            _ => None,
        }
    }

    /// Keeps the catalogue empty when there is no cache and refuses non-persistent edits.
    pub fn without_cache(&self) -> Result<Value, CacheError> {
        if matches!(self, Self::List) {
            Ok(json!([]))
        } else {
            Err(CacheError::Invalid(
                "Project goals require the local cache.",
            ))
        }
    }

    /// Reads the latest row and applies each write within one SQLite transaction.
    pub fn execute(self, database: &mut Connection, request: &Value) -> Result<Value, CacheError> {
        if matches!(self, Self::List) {
            let project = required(&request["projectId"], "Project id is required.")?;
            return list(database, project, request["includeArchived"] == true);
        }
        let tx = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = if matches!(self, Self::Create) {
            create(&tx, request)?
        } else {
            let id = required(&request["goalId"], "Goal id is required.")?;
            let current = read(&tx, id)?;
            self.mutate(&tx, id, &current, &request["patch"])?
        };
        tx.commit()?;
        Ok(result)
    }

    /// Preserves the existing goal ID across definition changes, archive transitions and syncs.
    fn mutate(
        self,
        db: &Connection,
        id: &str,
        current: &Value,
        patch: &Value,
    ) -> Result<Value, CacheError> {
        match self {
            Self::Update => update(db, id, current, patch)?,
            Self::Execution => update_execution(db, id, current, patch)?,
            Self::Archive | Self::Unarchive => {
                set_archived(db, id, current, matches!(self, Self::Archive))?
            }
            Self::Delete => {
                if !current["launchedAt"].is_null() {
                    return Err(CacheError::Invalid(
                        "A launched goal cannot be deleted; archive it instead.",
                    ));
                }
                db.execute("DELETE FROM project_goals WHERE id=?1", [id])?;
                return Ok(Value::Null);
            }
            _ => unreachable!("checked project goal mutation"),
        }
        read(db, id)
    }
}

/// Reads the same ordered project goal catalogue used before the backend switch.
fn list(db: &Connection, project: &str, include_archived: bool) -> Result<Value, CacheError> {
    let sql = format!("{GOAL_ROW} WHERE project_id=?1 AND (?2 OR is_archived=0)
        ORDER BY CASE status WHEN 'active' THEN 0 WHEN 'paused' THEN 1 WHEN 'draft' THEN 2
          WHEN 'blocked' THEN 3 WHEN 'usageLimited' THEN 4 WHEN 'budgetLimited' THEN 5 WHEN 'complete' THEN 6
          WHEN 'error' THEN 7 ELSE 8 END, updated_at DESC, created_at, id");
    let mut statement = db.prepare(&sql)?;
    let goals = statement.query_map(params![project, include_archived], |row| {
        row.get::<_, String>(0)
    })?;
    let goals = goals
        .map(|value| decode(&value?))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!(goals))
}

/// Reads one stable goal and reports a missing historical ID explicitly.
fn read(db: &Connection, id: &str) -> Result<Value, CacheError> {
    let row = db
        .query_row(&format!("{GOAL_ROW} WHERE id=?1"), [id], |row| {
            row.get::<_, String>(0)
        })
        .optional()?
        .ok_or(CacheError::Invalid("Project goal not found."))?;
    decode(&row)
}

/// Decodes SQL's projection of the public goal fields.
fn decode(row: &str) -> Result<Value, CacheError> {
    serde_json::from_str(row).map_err(|error| io::Error::other(error).into())
}

/// Creates an unlaunched draft and reserves a free generic name across concurrent clients.
fn create(db: &Connection, request: &Value) -> Result<Value, CacheError> {
    let project = required(&request["projectId"], "Project id is required.")?;
    let objective = objective(&request["objective"])?;
    let budget = budget(request.get("tokenBudget"))?;
    let name = match name(&request["name"])? {
        "" => next_name(db, project)?,
        name => name.to_owned(),
    };
    let id = Uuid::new_v4().to_string();
    db.execute("INSERT INTO project_goals(id,project_id,name,objective,token_budget,created_at,updated_at)
        VALUES(?1,?2,?3,?4,?5,strftime('%Y-%m-%dT%H:%M:%fZ','now'),strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        params![id, project, name, objective, budget])?;
    read(db, &id)
}

/// Edits drafts without overwriting fields omitted by another client or mutating launched content.
fn update(db: &Connection, id: &str, current: &Value, patch: &Value) -> Result<(), CacheError> {
    let next_name = if let Some(value) = patch.get("name") {
        let reserved = name(value)?;
        if reserved.is_empty() {
            return Err(CacheError::Invalid("Goal name is required."));
        }
        reserved
    } else {
        current["name"].as_str().unwrap_or_default()
    };
    if !current["launchedAt"].is_null()
        && (patch.get("objective").is_some() || patch.get("tokenBudget").is_some())
    {
        return Err(CacheError::Invalid(
            "A launched goal's objective and budget cannot be changed.",
        ));
    }
    let next_objective = patch
        .get("objective")
        .map(objective)
        .transpose()?
        .unwrap_or_else(|| current["objective"].as_str().unwrap_or_default());
    let next_budget = if let Some(value) = patch.get("tokenBudget") {
        budget(Some(value))?
    } else {
        current["tokenBudget"].as_i64()
    };
    db.execute(
        "UPDATE project_goals SET name=?2,objective=?3,token_budget=?4,
      updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1",
        params![id, next_name, next_objective, next_budget],
    )?;
    Ok(())
}

/// Records native execution while keeping the original source, chat and terminal state stable.
fn update_execution(
    db: &Connection,
    id: &str,
    current: &Value,
    patch: &Value,
) -> Result<(), CacheError> {
    if current["isArchived"] == true {
        return Err(CacheError::Invalid(
            "An archived goal cannot receive execution updates.",
        ));
    }
    let status = required(&patch["status"], "Invalid project goal execution status.")?;
    if !matches!(status, "active" | "paused") && !finished(status) {
        return Err(CacheError::Invalid(
            "Invalid project goal execution status.",
        ));
    }
    if finished(current["status"].as_str().unwrap_or_default()) && current["status"] != status {
        return Err(CacheError::Invalid(
            "A finished goal cannot change its status.",
        ));
    }
    let source = execution_text(patch, current, "sourceId")?;
    let thread = execution_text(patch, current, "threadId")?;
    if !current["threadId"].is_null() && thread != current["threadId"].as_str() {
        return Err(CacheError::Invalid(
            "A project goal cannot be moved to another chat.",
        ));
    }
    if !current["sourceId"].is_null() && source != current["sourceId"].as_str() {
        return Err(CacheError::Invalid(
            "A project goal cannot be moved to another Codex source.",
        ));
    }
    if current["launchedAt"].is_null() && (source.is_none() || thread.is_none()) {
        return Err(CacheError::Invalid(
            "The first execution update must identify its source and chat.",
        ));
    }
    let workspace = execution_text(patch, current, "workspaceId")?;
    let cwd = execution_text(patch, current, "cwd")?;
    let tokens = counter(
        patch,
        current,
        "tokensUsed",
        "Goal tokens used must be a non-negative integer.",
    )?;
    let time = counter(
        patch,
        current,
        "timeUsedSeconds",
        "Goal time used must be a non-negative integer.",
    )?;
    let now: String = db.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
        row.get(0)
    })?;
    let launched = current["launchedAt"]
        .as_str()
        .or(text_field(patch.get("launchedAt"))?)
        .unwrap_or(&now);
    let paused = milestone(patch, current, "pausedAt", status == "paused", &now)?;
    let completed = milestone(patch, current, "completedAt", finished(status), &now)?;
    let synced = text_field(patch.get("lastSyncedAt"))?.unwrap_or(&now);
    db.execute("UPDATE project_goals SET status=?2,source_id=?3,thread_id=?4,workspace_id=?5,cwd=?6,
        tokens_used=?7,time_used_seconds=?8,launched_at=?9,paused_at=?10,completed_at=?11,last_synced_at=?12,
        updated_at=?13 WHERE id=?1",
        params![id, status, source, thread, workspace, cwd, tokens, time, launched, paused, completed, synced, now])?;
    Ok(())
}

/// Archives only idle definitions and leaves execution history intact when restoring them.
fn set_archived(
    db: &Connection,
    id: &str,
    current: &Value,
    archive: bool,
) -> Result<(), CacheError> {
    if archive && matches!(current["status"].as_str(), Some("active" | "paused")) {
        return Err(CacheError::Invalid(
            "An active or paused goal must be stopped before it can be archived.",
        ));
    }
    if current["isArchived"] != archive {
        db.execute(
            "UPDATE project_goals SET is_archived=?2,
            archived_at=CASE WHEN ?2 THEN strftime('%Y-%m-%dT%H:%M:%fZ','now') END,
            updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1",
            params![id, archive],
        )?;
    }
    Ok(())
}

/// Trims required identifiers and descriptive fields before querying or mutating SQLite.
fn required<'a>(value: &'a Value, message: &'static str) -> Result<&'a str, CacheError> {
    value
        .as_str()
        .map(trim)
        .filter(|value| !value.is_empty())
        .ok_or(CacheError::Invalid(message))
}

/// Matches the existing JavaScript treatment of Unicode whitespace and a leading BOM.
fn trim(value: &str) -> &str {
    value.trim_matches(|character: char| character.is_whitespace() || character == '\u{feff}')
}

/// Normalizes names and keeps the existing limit in Unicode characters.
fn name(value: &Value) -> Result<&str, CacheError> {
    let value = value
        .as_str()
        .map(trim)
        .ok_or(CacheError::Invalid("Goal name is required."))?;
    if value.chars().take(121).count() > 120 {
        return Err(CacheError::Invalid(
            "Goal name is limited to 120 characters.",
        ));
    }
    Ok(value)
}

/// Validates the objective using the same character limit as the native Codex goal.
fn objective(value: &Value) -> Result<&str, CacheError> {
    let value = required(value, "Goal objective is required.")?;
    if value.chars().take(4001).count() > 4000 {
        return Err(CacheError::Invalid(
            "Goal objective is limited to 4000 characters.",
        ));
    }
    Ok(value)
}

/// Treats an explicit null as no limit and rejects an invalid or omitted budget.
fn budget(value: Option<&Value>) -> Result<Option<i64>, CacheError> {
    match value {
        Some(Value::Null) => Ok(None),
        value => value
            .and_then(Value::as_i64)
            .filter(|budget| *budget > 0)
            .map(Some)
            .ok_or(CacheError::Invalid(
                "Goal token budget must be a positive integer or null.",
            )),
    }
}

/// Chooses the first available generic name among active and archived goals in a project.
fn next_name(db: &Connection, project: &str) -> Result<String, CacheError> {
    let mut query = db.prepare("SELECT name FROM project_goals WHERE project_id=?1")?;
    let names = query
        .query_map([project], |row| row.get(0))?
        .collect::<rusqlite::Result<BTreeSet<String>>>()?;
    for index in 1..=names.len() + 1 {
        let candidate = format!("Goal {index}");
        if !names.contains(&candidate) {
            return Ok(candidate);
        }
    }
    unreachable!("a finite set cannot occupy more goal names than it has entries")
}

/// Retains omitted identifiers and permits explicit nulls for optional execution fields.
fn execution_text<'a>(
    patch: &'a Value,
    current: &'a Value,
    key: &str,
) -> Result<Option<&'a str>, CacheError> {
    if let Some(value) = patch.get(key) {
        return Ok(text_field(Some(value))?
            .map(trim)
            .filter(|value| !value.is_empty()));
    }
    Ok(current[key].as_str())
}

/// Allows execution metadata to carry strings or explicit nulls.
fn text_field(value: Option<&Value>) -> Result<Option<&str>, CacheError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or(CacheError::Invalid("Invalid goal execution metadata.")),
    }
}

/// Defaults newly reached milestones to the persisted time or the current transaction time.
fn milestone<'a>(
    patch: &'a Value,
    current: &'a Value,
    key: &str,
    reached: bool,
    now: &'a str,
) -> Result<Option<&'a str>, CacheError> {
    let value = text_field(patch.get(key))?;
    if reached {
        Ok(value.or(current[key].as_str()).or(Some(now)))
    } else if patch.get(key).is_some() {
        Ok(value)
    } else {
        Ok(current[key].as_str())
    }
}

/// Prevents older execution snapshots from reducing persisted totals.
fn counter(
    patch: &Value,
    current: &Value,
    key: &str,
    message: &'static str,
) -> Result<i64, CacheError> {
    let previous = current[key].as_i64().unwrap_or_default();
    let Some(value) = patch.get(key) else {
        return Ok(previous);
    };
    value
        .as_i64()
        .filter(|count| *count >= 0)
        .map(|count| count.max(previous))
        .ok_or(CacheError::Invalid(message))
}

/// Identifies statuses that cannot transition to a new run.
fn finished(status: &str) -> bool {
    matches!(
        status,
        "blocked" | "usageLimited" | "budgetLimited" | "complete" | "error"
    )
}
