mod catalog;
mod initial;
mod project_identity;
mod projects;
mod sources;
#[cfg(test)]
mod tests;
mod workspace_lifecycle;
mod workspaces;

use std::io;
use std::path::Path;

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};

use crate::cache_profile::{self, BUSY_TIMEOUT};

const LAST_SUPPORTED: i64 = 58;
const LEDGER: &str = "CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL
);";

/// Recognizes the complete migration ledger or an empty database from interrupted initialization.
pub(crate) fn supported_version(connection: &Connection) -> rusqlite::Result<Option<i64>> {
    let target = cache_profile::schema_version();
    Ok(migration_version(connection)?.filter(|version| {
        *version == target || (target == LAST_SUPPORTED && (0..LAST_SUPPORTED).contains(version))
    }))
}

/// Applies the entire pending history under the same writer lock used by the Node backend.
pub(crate) fn upgrade(database: &Path) -> io::Result<bool> {
    let mut connection = cache_profile::open(database, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(io::Error::other)?;
    connection
        .busy_timeout(BUSY_TIMEOUT)
        .map_err(io::Error::other)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let Some(current) = supported_version(&transaction).map_err(io::Error::other)? else {
        return Ok(false);
    };
    if current == 0 {
        transaction
            .execute_batch(LEDGER)
            .map_err(io::Error::other)?;
    }
    for version in (current + 1)..=LAST_SUPPORTED {
        apply(&transaction, version).map_err(|error| {
            io::Error::other(format!(
                "Cannot upgrade the cache to schema {version}: {error}"
            ))
        })?;
    }
    transaction.commit().map_err(io::Error::other)?;
    Ok(true)
}

/// Allows unstamped initialization only when the file does not contain application data.
fn migration_version(connection: &Connection) -> rusqlite::Result<Option<i64>> {
    if let Some(version @ 1..) = cache_profile::recorded_version(connection)? {
        return Ok(Some(version));
    }
    let empty: bool = connection.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema
          WHERE name <> 'schema_migrations' AND name NOT GLOB 'sqlite_*')",
        [],
        |row| row.get(0),
    )?;
    if !empty {
        return Ok(None);
    }
    if table_exists(connection, "schema_migrations")? {
        let empty_ledger = connection.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM schema_migrations)",
            [],
            |row| row.get::<_, bool>(0),
        )?;
        return Ok(empty_ledger.then_some(0));
    }
    Ok(Some(0))
}

/// Runs the historical transform and records it only after its changes have succeeded.
fn apply(database: &Connection, version: i64) -> rusqlite::Result<()> {
    let applied_at: String =
        database.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')", [], |row| {
            row.get(0)
        })?;
    // These releases rebuild tables that still have children. Configure the connection directly
    // because changing the foreign_keys pragma inside the writer transaction has no effect.
    let rebuild = matches!(version, 4 | 5 | 16);
    database.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, !rebuild)?;
    match version {
        1..=18 => initial::apply(database, version, &applied_at)?,
        19..=27 => catalog::apply(database, version)?,
        28..=42 => workspaces::apply(database, version)?,
        43..=52 => workspace_lifecycle::apply(database, version)?,
        53 => add_transition_history(database)?,
        54 => add_deferred_removals(database)?,
        55 => add_removal_force(database)?,
        56 => add_discussion_fields(database)?,
        57 => guard_discussion_creation(database)?,
        58 => database.execute_batch(
            "CREATE TABLE IF NOT EXISTS chat_send_receipts (
                actor_id TEXT NOT NULL,
                request_id TEXT NOT NULL,
                fingerprint TEXT NOT NULL,
                message_id TEXT NOT NULL UNIQUE,
                source_id TEXT NOT NULL,
                thread_id TEXT,
                expected_turn_id TEXT,
                reservation_id TEXT,
                state TEXT NOT NULL CHECK (state IN ('creating', 'ready', 'sent', 'accepted', 'rejected')),
                turn_id TEXT,
                PRIMARY KEY (actor_id, request_id)
            );",
        )?,
        _ => unreachable!("version outside the cache migration history"),
    }
    if rebuild {
        database.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)?;
        let mut check = database.prepare("PRAGMA foreign_key_check")?;
        if check.query([])?.next()?.is_some() {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY),
                Some("Foreign key validation failed after rebuilding a cache table.".into()),
            ));
        }
    }
    database.execute(
        "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
        (version, applied_at),
    )?;
    Ok(())
}

/// Tests for optional tables used by historical migrations.
fn table_exists(database: &Connection, name: &str) -> rusqlite::Result<bool> {
    database.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )
}

/// Adds a historical column only when a release has not already added it.
fn add_column_if_missing(
    database: &Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> rusqlite::Result<()> {
    let exists: bool = database.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
        (table, column),
        |row| row.get(0),
    )?;
    if !exists {
        // All three fragments are literals supplied by the versioned migration functions.
        database.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {definition}"
        ))?;
    }
    Ok(())
}

/// Starts recording verified workspace transitions without fabricating historical entries.
fn add_transition_history(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS workspace_transition_history (
            sequence INTEGER PRIMARY KEY AUTOINCREMENT,
            id TEXT NOT NULL UNIQUE,
            thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
            event_json TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS workspace_transition_history_thread
           ON workspace_transition_history(thread_id, sequence);",
    )
}

/// Keeps existing reservations and all guards while enabling multiple queued removals.
fn add_deferred_removals(connection: &Connection) -> rusqlite::Result<()> {
    let triggers = {
        let mut statement = connection.prepare(
            "SELECT name, sql FROM sqlite_schema WHERE type='trigger' AND sql LIKE '%workspace_removals%'",
        )?;
        statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (name, _) in &triggers {
        let name = name.replace('"', "\"\"");
        connection.execute_batch(&format!("DROP TRIGGER \"{name}\""))?;
    }
    connection.execute_batch(
        "CREATE TABLE workspace_removals_v54 (
            id TEXT PRIMARY KEY,
            workspace_id TEXT NOT NULL UNIQUE REFERENCES project_workspaces(id) ON DELETE RESTRICT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
            source_id TEXT NOT NULL,
            primary_workspace_id TEXT NOT NULL REFERENCES project_workspaces(id) ON DELETE RESTRICT,
            project_path TEXT NOT NULL,
            workspace_path TEXT NOT NULL,
            repository_path TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('preparing', 'submitting', 'uncertain')),
            git_exit_code INTEGER,
            deferred_state TEXT CHECK(deferred_state IN ('queued', 'blocked', 'processing')),
            requested_at TEXT,
            blocked_reason TEXT,
            CHECK(deferred_state NOT IN ('queued', 'blocked') OR (state = 'preparing' AND git_exit_code IS NULL))
         );
         INSERT INTO workspace_removals_v54
           (id, workspace_id, project_id, source_id, primary_workspace_id, project_path,
            workspace_path, repository_path, state, git_exit_code)
         SELECT id, workspace_id, project_id, source_id, primary_workspace_id, project_path,
                workspace_path, repository_path, state, git_exit_code FROM workspace_removals;
         DROP TABLE workspace_removals;
         ALTER TABLE workspace_removals_v54 RENAME TO workspace_removals;
         CREATE UNIQUE INDEX workspace_removals_active_repository ON workspace_removals(source_id, repository_path)
           WHERE deferred_state IS NULL OR deferred_state = 'processing';",
    )?;
    for (_, sql) in triggers {
        connection.execute_batch(&sql)?;
    }
    Ok(())
}

/// Keeps existing removal reservations on the same consent level.
fn add_removal_force(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "ALTER TABLE workspace_removals
         ADD COLUMN force INTEGER NOT NULL DEFAULT 0 CHECK(force IN (0, 1));",
    )
}

/// Adds discussion metadata without changing existing project or source identities.
fn add_discussion_fields(connection: &Connection) -> rusqlite::Result<()> {
    let mut has_column = connection
        .prepare("SELECT EXISTS(SELECT 1 FROM pragma_table_info('projects') WHERE name=?1)")?;
    for (name, sql) in [
        (
            "kind",
            "ALTER TABLE projects ADD COLUMN kind TEXT NOT NULL DEFAULT 'project'
                  CHECK(kind IN ('project', 'discussion'))",
        ),
        (
            "discussion_key",
            "ALTER TABLE projects ADD COLUMN discussion_key TEXT",
        ),
        (
            "discussion_creation_cancelled",
            "ALTER TABLE projects ADD COLUMN discussion_creation_cancelled
                  INTEGER NOT NULL DEFAULT 0 CHECK(discussion_creation_cancelled IN (0, 1))",
        ),
        (
            "discussion_thread_id",
            "ALTER TABLE projects ADD COLUMN discussion_thread_id TEXT",
        ),
    ] {
        if !has_column.query_row([name], |row| row.get::<_, bool>(0))? {
            connection.execute_batch(sql)?;
        }
    }
    connection.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS projects_discussion_key ON projects(discussion_key)
         WHERE discussion_key IS NOT NULL;",
    )
}

/// Prevents competing writers from reserving another unbound discussion thread.
fn guard_discussion_creation(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS protect_discussion_creation
         BEFORE INSERT ON workspace_execution_reservations
         WHEN NEW.thread_id IS NULL AND EXISTS (
           SELECT 1 FROM projects p WHERE p.id = NEW.project_id AND p.kind = 'discussion'
           AND (p.discussion_creation_cancelled = 1 OR p.discussion_thread_id IS NOT NULL
             OR EXISTS (SELECT 1 FROM workspace_execution_reservations r WHERE r.project_id = p.id))
         ) BEGIN SELECT RAISE(ABORT, 'Discussion creation is already reserved, confirmed, or cancelled.'); END;",
    )
}
