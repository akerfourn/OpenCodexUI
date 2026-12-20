use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::cache_queue::CacheError;
use crate::project_tasks::trim;

/// Handles the existing project tree requests against the shared cache.
pub(crate) enum Operation {
    List,
    Create,
    Update,
    Delete,
    Assign,
}

impl Operation {
    /// Selects the project group methods from the desktop protocol.
    pub fn for_request(method: &str) -> Option<Self> {
        match method {
            "projectGroups.list" => Some(Self::List),
            "projectGroups.create" => Some(Self::Create),
            "projectGroups.update" => Some(Self::Update),
            "projectGroups.delete" => Some(Self::Delete),
            "projectGroups.assignProject" => Some(Self::Assign),
            _ => None,
        }
    }

    /// Preserves the empty snapshot available when desktop storage fails.
    pub fn without_cache(&self) -> Result<Value, CacheError> {
        match self {
            Self::List => Ok(json!({ "groups": [], "items": [] })),
            _ => Err(CacheError::Invalid("Project group storage is unavailable.")),
        }
    }

    /// Reads a consistent snapshot and reserves the writer before any mutation reads.
    pub fn execute(self, database: &mut Connection, request: &Value) -> Result<Value, CacheError> {
        let behavior = match self {
            Self::List => TransactionBehavior::Deferred,
            _ => TransactionBehavior::Immediate,
        };
        let transaction = database.transaction_with_behavior(behavior)?;
        match self {
            Self::List => {}
            Self::Create => create(&transaction, request)?,
            Self::Update => update(&transaction, request)?,
            Self::Delete => delete(&transaction, request)?,
            Self::Assign => assign(&transaction, request)?,
        }
        let result = snapshot(&transaction)?;
        transaction.commit()?;
        Ok(result)
    }
}

/// Reads the groups and mixed siblings in the same order as the desktop cache.
fn snapshot(database: &Connection) -> Result<Value, CacheError> {
    let mut groups = database.prepare(
        "SELECT id, name, color, is_collapsed, created_at, updated_at
         FROM project_groups ORDER BY created_at ASC, id ASC",
    )?;
    let groups = groups
        .query_map([], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?, "name": row.get::<_, String>(1)?,
                "color": color(Some(&row.get::<_, String>(2)?)),
                "isCollapsed": row.get::<_, i64>(3)? == 1,
                "createdAt": row.get::<_, String>(4)?, "updatedAt": row.get::<_, String>(5)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut items = database.prepare(
        "SELECT item_type, group_id, project_id, parent_group_id, sort_order
         FROM project_tree_items
         ORDER BY parent_group_id IS NOT NULL, parent_group_id, sort_order, item_type",
    )?;
    let items = items
        .query_map([], tree_item)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({ "groups": groups, "items": items }))
}

/// Converts a tree row to the corresponding group or project reference.
fn tree_item(row: &Row<'_>) -> rusqlite::Result<Value> {
    let kind: String = row.get(0)?;
    let mut item = json!({
        "type": kind, "parentGroupId": row.get::<_, Option<String>>(3)?,
        "sortOrder": row.get::<_, i64>(4)?,
    });
    if kind == "group" {
        item["groupId"] = json!(row.get::<_, String>(1)?);
    } else {
        item["projectId"] = json!(row.get::<_, String>(2)?);
    }
    Ok(item)
}

/// Appends a newly created group to the requested parent.
fn create(database: &Connection, request: &Value) -> Result<(), CacheError> {
    let name = group_name(&request["name"])?;
    let parent = optional_id(&request["parentGroupId"])?;
    if let Some(parent) = parent {
        read_group(database, parent)?;
    }
    let id = Uuid::new_v4().to_string();
    database.execute(
        "INSERT INTO project_groups (id, name, color, is_collapsed, created_at, updated_at)
         VALUES (?1, ?2, ?3, 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                 strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
        params![id, name, color(request["color"].as_str())],
    )?;
    database.execute(
        "INSERT INTO project_tree_items (item_type, group_id, parent_group_id, sort_order)
         VALUES ('group', ?1, ?2, ?3)",
        params![id, parent, next_order(database, parent)?],
    )?;
    Ok(())
}

/// Merges a partial group update under the writer reservation.
fn update(database: &Connection, request: &Value) -> Result<(), CacheError> {
    let id = group_id(request)?;
    let (name, old_color, collapsed) = read_group(database, id)?;
    let patch = request["patch"]
        .as_object()
        .ok_or(CacheError::Invalid("Expected a group patch."))?;
    let name = match patch.get("name") {
        Some(value) => group_name(value)?,
        None => &name,
    };
    let next_color = match patch.get("color") {
        Some(value) => color(value.as_str()),
        None => color(Some(&old_color)),
    };
    let collapsed = match patch.get("isCollapsed") {
        Some(value) => value
            .as_bool()
            .ok_or(CacheError::Invalid("Invalid group collapsed state."))?,
        None => collapsed,
    };
    database.execute(
        "UPDATE project_groups SET name = ?2, color = ?3, is_collapsed = ?4,
           updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
        params![id, name, next_color, collapsed],
    )?;
    Ok(())
}

/// Promotes direct children before cascading removal of the group.
fn delete(database: &Connection, request: &Value) -> Result<(), CacheError> {
    let id = group_id(request)?;
    read_group(database, id)?;
    let parent: Option<String> = database
        .query_row(
            "SELECT parent_group_id FROM project_tree_items WHERE group_id = ?1",
            [id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    database.execute(
        "UPDATE project_tree_items SET parent_group_id = ?2 WHERE parent_group_id = ?1",
        params![id, parent],
    )?;
    database.execute("DELETE FROM project_groups WHERE id = ?1", [id])?;
    Ok(())
}

/// Appends a project to a destination while preserving its source and other metadata.
fn assign(database: &Connection, request: &Value) -> Result<(), CacheError> {
    let project = request["projectId"]
        .as_str()
        .ok_or(CacheError::Invalid("Project does not exist."))?;
    let exists: bool = database.query_row(
        "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)",
        [project],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(CacheError::Invalid("Project does not exist."));
    }
    let parent = optional_id(&request["groupId"])?;
    if let Some(parent) = parent {
        read_group(database, parent)?;
    }
    database.execute(
        "INSERT INTO project_tree_items (item_type, project_id, parent_group_id, sort_order)
         SELECT 'project', ?1, NULL, ?2
         WHERE NOT EXISTS (SELECT 1 FROM project_tree_items WHERE project_id = ?1)",
        params![project, next_order(database, None)?],
    )?;
    database.execute(
        "UPDATE project_tree_items SET parent_group_id = ?2, sort_order = ?3 WHERE project_id = ?1",
        params![project, parent, next_order(database, parent)?],
    )?;
    Ok(())
}

/// Finds the current group settings and rejects unknown IDs.
fn read_group(database: &Connection, id: &str) -> Result<(String, String, bool), CacheError> {
    database
        .query_row(
            "SELECT name, color, is_collapsed FROM project_groups WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)? == 1)),
        )
        .optional()?
        .ok_or(CacheError::Invalid("Project group does not exist."))
}

/// Returns the next position in the mixed sibling list.
fn next_order(database: &Connection, parent: Option<&str>) -> rusqlite::Result<i64> {
    database.query_row(
        "SELECT COALESCE(MAX(sort_order) + 1, 0) FROM project_tree_items WHERE parent_group_id IS ?1",
        [parent], |row| row.get(0),
    )
}

/// Validates the ID of an existing group operation.
fn group_id(request: &Value) -> Result<&str, CacheError> {
    request["groupId"]
        .as_str()
        .ok_or(CacheError::Invalid("Project group does not exist."))
}

/// Treats an absent destination as the root of the project tree.
fn optional_id(value: &Value) -> Result<Option<&str>, CacheError> {
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_str()
        .map(Some)
        .ok_or(CacheError::Invalid("Project group does not exist."))
}

/// Normalizes names according to the existing JavaScript whitespace rules.
fn group_name(value: &Value) -> Result<&str, CacheError> {
    value
        .as_str()
        .map(trim)
        .filter(|name| !name.is_empty())
        .ok_or(CacheError::Invalid("Project group name is required."))
}

/// Uses the colour palette shared with source badges and the legacy cache.
fn color(value: Option<&str>) -> &str {
    match value {
        Some(
            value @ ("blue" | "indigo" | "purple" | "pink" | "red" | "orange" | "amber" | "teal"),
        ) => value,
        _ => "blue",
    }
}
