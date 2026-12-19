use rusqlite::Connection;

use super::{add_column_if_missing, projects, sources};

/// Applies one numbered step from the original SQLite cache migrations.
pub(super) fn apply(database: &Connection, version: i64, applied_at: &str) -> rusqlite::Result<()> {
    match version {
        1 => create_initial_tables(database),
        2 => preserve_codex_titles(database),
        3 => sources::create_sources(database, applied_at),
        4 => remove_implicit_source(database),
        5 => sources::migrate_source_settings(database),
        6 => sources::replace_default_source_id(database),
        7 => add_hidden_projects(database),
        8 => create_logs(database),
        9 => create_commands(database),
        10 => add_thread_token_usage(database),
        11 => add_project_preferences(database),
        12 => add_source_detection_state(database),
        13 => add_archived_threads(database),
        14 => create_project_tasks(database),
        15 => order_project_commands(database),
        16 => projects::rekey_projects(database),
        17 => sources::split_source_kinds(database, applied_at),
        18 => add_thread_lineage(database),
        _ => unreachable!("version outside this migration group"),
    }
}

/// Creates the initial cache schema.
fn create_initial_tables(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS projects (
              id TEXT PRIMARY KEY,
              source_id TEXT,
              source_key TEXT NOT NULL DEFAULT 'orphan',
              path TEXT NOT NULL,
              default_name TEXT NOT NULL,
              display_name TEXT,
              is_hidden INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL,
              last_seen_at TEXT NOT NULL,
              UNIQUE(source_key, path)
            );

            CREATE TABLE IF NOT EXISTS threads (
              id TEXT PRIMARY KEY,
              source_id TEXT,
              project_id TEXT REFERENCES projects(id) ON DELETE SET NULL,
              cwd TEXT,
              branch_name TEXT,
              title TEXT NOT NULL,
              preview TEXT,
              model TEXT,
              reasoning_effort TEXT,
              status TEXT,
              created_at TEXT,
              updated_at TEXT,
              last_synced_at TEXT,
              newest_turn_id TEXT,
              oldest_turn_id TEXT,
              older_cursor TEXT,
              has_loaded_latest INTEGER NOT NULL DEFAULT 0,
              has_loaded_all_older_turns INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS turns (
              thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
              id TEXT NOT NULL,
              status TEXT,
              started_at TEXT,
              completed_at TEXT,
              duration_ms INTEGER,
              item_count INTEGER NOT NULL DEFAULT 0,
              raw_json TEXT NOT NULL,
              updated_at TEXT NOT NULL,
              PRIMARY KEY(thread_id, id)
            );

            CREATE INDEX IF NOT EXISTS idx_threads_project_updated
              ON threads(project_id, updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_threads_updated
              ON threads(updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_turns_thread_started
              ON turns(thread_id, started_at);
        "#,
    )
}

/// Adds custom and Codex title columns to cached threads.
fn preserve_codex_titles(database: &Connection) -> rusqlite::Result<()> {
    add_column_if_missing(
        database,
        "threads",
        "codex_title",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    add_column_if_missing(database, "threads", "custom_title", "TEXT")?;
    database.execute_batch(
        r#"
            UPDATE threads SET
            custom_title = CASE
              WHEN title <> '' AND title <> COALESCE(preview, '') THEN title
              ELSE custom_title
            END,
            codex_title = CASE
              WHEN title = COALESCE(preview, '') THEN title
              ELSE codex_title
            END;
        "#,
    )
}

/// Rebuilds projects to remove implicit legacy default associations.
fn remove_implicit_source(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            DROP TABLE IF EXISTS projects_next;

            CREATE TABLE IF NOT EXISTS projects_next (
              id TEXT PRIMARY KEY,
              source_id TEXT,
              source_key TEXT NOT NULL DEFAULT 'orphan',
              path TEXT NOT NULL,
              default_name TEXT NOT NULL,
              display_name TEXT,
              is_hidden INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL,
              last_seen_at TEXT NOT NULL,
              UNIQUE(source_key, path)
            );

            INSERT INTO projects_next (
              id,
              source_id,
              source_key,
              path,
              default_name,
              display_name,
              is_hidden,
              created_at,
              updated_at,
              last_seen_at
            )
            SELECT
              id,
              CASE WHEN source_id = 'default' THEN NULL ELSE source_id END,
              CASE
                WHEN source_id IS NULL OR source_id = 'default' THEN 'orphan'
                ELSE source_id
              END,
              path,
              default_name,
              display_name,
              0,
              created_at,
              updated_at,
              last_seen_at
            FROM projects;

            DROP TABLE projects;
            ALTER TABLE projects_next RENAME TO projects;
            UPDATE projects SET source_id = NULL WHERE source_id = 'default';
            UPDATE threads SET source_id = NULL WHERE source_id = 'default';
        "#,
    )
}

/// Adds hidden-project support.
fn add_hidden_projects(database: &Connection) -> rusqlite::Result<()> {
    add_column_if_missing(
        database,
        "projects",
        "is_hidden",
        "INTEGER NOT NULL DEFAULT 0",
    )
}

/// Adds application log persistence.
fn create_logs(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS logs (
              id TEXT PRIMARY KEY,
              type TEXT NOT NULL,
              message TEXT NOT NULL,
              details_json TEXT,
              created_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_logs_created
              ON logs(created_at DESC, id DESC);
        "#,
    )
}

/// Adds per-project command configuration.
fn create_commands(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS project_commands (
              id TEXT PRIMARY KEY,
              project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
              name TEXT NOT NULL,
              command TEXT NOT NULL,
              allow_parallel INTEGER NOT NULL DEFAULT 0,
              persist_logs INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_project_commands_project
              ON project_commands(project_id, created_at ASC);
        "#,
    )
}

/// Adds nullable per-thread token usage cache.
fn add_thread_token_usage(database: &Connection) -> rusqlite::Result<()> {
    add_column_if_missing(database, "threads", "token_usage_json", "TEXT")
}

/// Adds nullable project preferences.
fn add_project_preferences(database: &Connection) -> rusqlite::Result<()> {
    add_column_if_missing(database, "projects", "preferences_json", "TEXT")
}

/// Adds nullable source diagnostics for last Codex CLI detection.
fn add_source_detection_state(database: &Connection) -> rusqlite::Result<()> {
    add_column_if_missing(database, "sources", "last_detected_codex_version", "TEXT")?;
    add_column_if_missing(database, "sources", "last_detected_codex_at", "TEXT")?;
    add_column_if_missing(database, "sources", "last_detection_error", "TEXT")
}

/// Adds an archive marker to cached threads.
fn add_archived_threads(database: &Connection) -> rusqlite::Result<()> {
    add_column_if_missing(
        database,
        "threads",
        "is_archived",
        "INTEGER NOT NULL DEFAULT 0",
    )
}

/// Adds local project tasks.
fn create_project_tasks(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS project_tasks (
              id TEXT PRIMARY KEY,
              project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
              title TEXT NOT NULL,
              description TEXT NOT NULL DEFAULT '',
              status TEXT NOT NULL DEFAULT 'todo',
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_project_tasks_project_status
              ON project_tasks(project_id, status, updated_at DESC);
        "#,
    )
}

/// Adds stable user-defined ordering to project commands.
fn order_project_commands(database: &Connection) -> rusqlite::Result<()> {
    add_column_if_missing(database, "project_commands", "sort_order", "INTEGER")?;
    database.execute_batch(
        r#"
            UPDATE project_commands
            SET sort_order = (
              SELECT COUNT(*)
              FROM project_commands AS earlier
              WHERE
                earlier.project_id = project_commands.project_id
                AND (
                  earlier.created_at < project_commands.created_at
                  OR (
                    earlier.created_at = project_commands.created_at
                    AND earlier.name <= project_commands.name
                  )
                )
            ) - 1
            WHERE sort_order IS NULL;

            CREATE INDEX IF NOT EXISTS idx_project_commands_project_sort
              ON project_commands(project_id, sort_order ASC);
        "#,
    )
}

/// Adds thread ancestry metadata reported by Codex sub-agent sessions.
fn add_thread_lineage(database: &Connection) -> rusqlite::Result<()> {
    add_column_if_missing(database, "threads", "session_id", "TEXT")?;
    add_column_if_missing(database, "threads", "parent_thread_id", "TEXT")?;
    add_column_if_missing(database, "threads", "thread_source", "TEXT")?;
    add_column_if_missing(database, "threads", "agent_nickname", "TEXT")?;
    add_column_if_missing(database, "threads", "agent_role", "TEXT")?;
    database.execute_batch(
        r#"
            CREATE INDEX IF NOT EXISTS idx_threads_parent_updated
            ON threads(parent_thread_id, updated_at DESC);
        "#,
    )
}
