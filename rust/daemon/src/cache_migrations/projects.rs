use rusqlite::types::ToSqlOutput::Borrowed;
use rusqlite::{Connection, params};

use super::project_identity::{Identity, historic_identity};

/// Rebuilds the project catalog and updates every reference to the old path-only identities.
pub(super) fn rekey_projects(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        "DROP TABLE IF EXISTS temp.project_id_migrations;
         DROP TABLE IF EXISTS projects_next;
         CREATE TEMP TABLE project_id_migrations (old_id TEXT PRIMARY KEY, new_id TEXT NOT NULL);
         CREATE TABLE projects_next (
            id TEXT PRIMARY KEY,
            source_id TEXT,
            source_key TEXT NOT NULL DEFAULT 'orphan',
            path TEXT NOT NULL,
            default_name TEXT NOT NULL,
            display_name TEXT,
            is_hidden INTEGER NOT NULL DEFAULT 0,
            preferences_json TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            last_seen_at TEXT NOT NULL,
            UNIQUE(source_key, path)
         );",
    )?;
    copy_projects(database)?;
    database.execute_batch(
        "UPDATE threads
         SET project_id=(SELECT new_id FROM temp.project_id_migrations WHERE old_id=threads.project_id)
         WHERE project_id IN (SELECT old_id FROM temp.project_id_migrations);
         UPDATE project_commands
         SET project_id=(SELECT new_id FROM temp.project_id_migrations WHERE old_id=project_commands.project_id)
         WHERE project_id IN (SELECT old_id FROM temp.project_id_migrations);
         UPDATE project_tasks
         SET project_id=(SELECT new_id FROM temp.project_id_migrations WHERE old_id=project_tasks.project_id)
         WHERE project_id IN (SELECT old_id FROM temp.project_id_migrations);
         DROP TABLE projects;
         ALTER TABLE projects_next RENAME TO projects;
         DROP TABLE temp.project_id_migrations;
         CREATE INDEX IF NOT EXISTS idx_projects_source_path ON projects(source_id, path);",
    )
}

/// Applies the original merge rules for aliases of the same normalized source path.
fn copy_projects(database: &Connection) -> rusqlite::Result<()> {
    let mut list = database.prepare(
        "SELECT id,source_id,path,default_name,display_name,is_hidden,preferences_json,created_at,updated_at,last_seen_at
         FROM projects",
    )?;
    let mut rows = list.query([])?;
    let mut insert = database.prepare(
        "INSERT INTO projects_next (id,source_id,source_key,path,default_name,display_name,is_hidden,
                   preferences_json,created_at,updated_at,last_seen_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
         ON CONFLICT(source_key,path) DO UPDATE SET
            source_id=COALESCE(excluded.source_id,projects_next.source_id),
            default_name=excluded.default_name,
            display_name=COALESCE(projects_next.display_name,excluded.display_name),
            is_hidden=CASE WHEN excluded.is_hidden=1 THEN 1 ELSE projects_next.is_hidden END,
            preferences_json=COALESCE(projects_next.preferences_json,excluded.preferences_json),
            updated_at=MAX(projects_next.updated_at,excluded.updated_at),
            last_seen_at=MAX(projects_next.last_seen_at,excluded.last_seen_at)",
    )?;
    let mut mapping = database
        .prepare("INSERT INTO temp.project_id_migrations (old_id,new_id) VALUES (?1,?2)")?;
    while let Some(row) = rows.next()? {
        let old_id: String = row.get(0)?;
        let source: Option<String> = row.get(1)?;
        let path: String = row.get(2)?;
        let source_key = source.as_deref().unwrap_or("orphan");
        let identity = historic_identity(&path, source_key)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        // A malformed blank path may still own user history. Keep its saved identity.
        let identity = match identity {
            Some(identity) => identity,
            None => Identity {
                id: old_id.clone(),
                path,
                name: row.get(3)?,
            },
        };
        insert.execute(params![
            identity.id,
            source,
            source_key,
            identity.path,
            identity.name,
            Borrowed(row.get_ref(4)?),
            Borrowed(row.get_ref(5)?),
            Borrowed(row.get_ref(6)?),
            Borrowed(row.get_ref(7)?),
            Borrowed(row.get_ref(8)?),
            Borrowed(row.get_ref(9)?)
        ])?;
        mapping.execute((&old_id, &identity.id))?;
    }
    Ok(())
}
