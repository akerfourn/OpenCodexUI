use rusqlite::types::ToSqlOutput::Borrowed;
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::add_column_if_missing;
use super::project_identity::trim_legacy;

const LEGACY_DEFAULT: &str = "default";
const LOCAL_SETTINGS: &str = r#"{"commandMode":"auto","command":null,"color":"blue","openFolderCommand":null,"openFileCommand":null}"#;

/// Creates the source catalog and seeds the original default source.
pub(super) fn create_sources(database: &Connection, now: &str) -> rusqlite::Result<()> {
    database.execute_batch(
        "CREATE TABLE IF NOT EXISTS sources (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            settings TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );",
    )?;
    database.execute(
        "INSERT INTO sources (id,kind,name,settings,created_at,updated_at)
         VALUES (?1,'local','Default',?2,?3,?3) ON CONFLICT(id) DO NOTHING",
        (LEGACY_DEFAULT, LOCAL_SETTINGS, now),
    )?;
    add_column_if_missing(database, "projects", "source_id", "TEXT")?;
    add_column_if_missing(database, "threads", "source_id", "TEXT")
}

/// Moves the two historical source layouts into the same JSON settings schema.
pub(super) fn migrate_source_settings(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        "DROP TABLE IF EXISTS sources_next;
         CREATE TABLE sources_next (
            id TEXT PRIMARY KEY, kind TEXT NOT NULL, name TEXT NOT NULL,
            settings TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL
         );",
    )?;
    let has_command_mode: bool = database.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sources') WHERE name='command_mode')",
        [],
        |row| row.get(0),
    )?;
    if has_command_mode {
        copy_command_settings(database)?;
    } else {
        database.execute_batch(
            "INSERT INTO sources_next (id,kind,name,settings,created_at,updated_at)
             SELECT id,kind,name,settings,created_at,updated_at FROM sources;",
        )?;
    }
    database.execute_batch("DROP TABLE sources; ALTER TABLE sources_next RENAME TO sources;")
}

/// Retains IDs, names and detection-independent metadata while moving command columns into JSON.
fn copy_command_settings(database: &Connection) -> rusqlite::Result<()> {
    let mut list = database
        .prepare("SELECT id,kind,name,command_mode,command,created_at,updated_at FROM sources")?;
    let mut rows = list.query([])?;
    let mut insert = database.prepare(
        "INSERT INTO sources_next (id,kind,name,settings,created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6)",
    )?;
    while let Some(row) = rows.next()? {
        let mode: Option<String> = row.get(3)?;
        let command = row.get::<_, Option<String>>(4)?;
        let settings = if mode.as_deref() == Some("custom") {
            settings_json(&json!({"command":command}), Some(false))?
        } else {
            LOCAL_SETTINGS.to_owned()
        };
        insert.execute(params![
            Borrowed(row.get_ref(0)?),
            Borrowed(row.get_ref(1)?),
            Borrowed(row.get_ref(2)?),
            settings,
            Borrowed(row.get_ref(5)?),
            Borrowed(row.get_ref(6)?)
        ])?;
    }
    Ok(())
}

/// Replaces the original sentinel ID and updates its remaining associations.
pub(super) fn replace_default_source_id(database: &Connection) -> rusqlite::Result<()> {
    let id = Uuid::new_v4().to_string();
    if database.execute(
        "UPDATE sources SET id=?1 WHERE id=?2",
        (&id, LEGACY_DEFAULT),
    )? != 0
    {
        database.execute(
            "UPDATE projects SET source_id=?1 WHERE source_id=?2",
            (&id, LEGACY_DEFAULT),
        )?;
        database.execute(
            "UPDATE threads SET source_id=?1 WHERE source_id=?2",
            (&id, LEGACY_DEFAULT),
        )?;
    }
    Ok(())
}

/// Converts a historic custom command into a source with the local opener access it used to have.
pub(super) fn split_source_kinds(database: &Connection, now: &str) -> rusqlite::Result<()> {
    let mut list = database.prepare("SELECT id,kind,settings FROM sources")?;
    let sources = list
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut update =
        database.prepare("UPDATE sources SET kind=?1,settings=?2,updated_at=?3 WHERE id=?4")?;
    for (id, kind, raw_settings) in sources {
        let settings: Value = serde_json::from_str(&raw_settings).unwrap_or(Value::Null);
        if settings["commandMode"] == "custom" {
            update.execute(("custom", settings_json(&settings, Some(true))?, now, id))?;
        } else if kind == "local" {
            update.execute(("local", settings_json(&settings, None)?, now, id))?;
        }
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Settings<'a> {
    command_mode: &'static str,
    command: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    has_local_access: Option<bool>,
    color: &'a str,
    open_folder_command: Option<&'a str>,
    open_file_command: Option<&'a str>,
}

/// Serializes the historical source settings with the same field order and defaults as Node.
fn settings_json(value: &Value, local_access: Option<bool>) -> rusqlite::Result<String> {
    let text = |key: &str| {
        value[key]
            .as_str()
            .map(trim_legacy)
            .filter(|text| !text.is_empty())
    };
    let color = match value["color"].as_str() {
        Some(
            color @ ("blue" | "indigo" | "purple" | "pink" | "red" | "orange" | "amber" | "teal"),
        ) => color,
        _ => "blue",
    };
    let settings = Settings {
        command_mode: if local_access.is_some() {
            "custom"
        } else {
            "auto"
        },
        command: local_access.and(text("command")),
        has_local_access: local_access,
        color,
        open_folder_command: text("openFolderCommand"),
        open_file_command: text("openFileCommand"),
    };
    serde_json::to_string(&settings)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}
