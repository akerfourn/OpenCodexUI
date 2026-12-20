use rusqlite::Connection;

use super::{add_column_if_missing, table_exists};

/// Applies one numbered step from the original SQLite cache migrations.
pub(super) fn apply(database: &Connection, version: i64) -> rusqlite::Result<()> {
    match version {
        28 => create_workspaces(database),
        29 => create_execution_reservations(database),
        30 => record_turn_workspaces(database),
        31 => scope_rule_files_to_workspaces(database),
        32 => create_transition_journal(database),
        33 => record_reservation_operation(database),
        34 => allow_unconfirmed_executions(database),
        35 => create_workspace_creation_journal(database),
        36 => name_existing_workspaces(database),
        37 => record_workspace_root(database),
        38 => create_project_goals(database),
        39 => classify_performance_logs(database),
        40 => preserve_command_execution_mode(database),
        41 => create_debug_configurations(database),
        42 => create_message_rendering(database),
        _ => unreachable!("version outside this migration group"),
    }
}

/// Adds primary workspaces without rewriting historical project identifiers.
fn create_workspaces(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE project_workspaces (
              id TEXT PRIMARY KEY,
              project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
              source_id TEXT,
              source_key TEXT NOT NULL,
              path TEXT NOT NULL,
              is_primary INTEGER NOT NULL DEFAULT 0 CHECK(is_primary IN (0, 1)),
              managed INTEGER NOT NULL DEFAULT 0 CHECK(managed IN (0, 1)),
              removed_at TEXT
            );
            CREATE UNIQUE INDEX idx_workspace_active_path
              ON project_workspaces(source_key, path) WHERE removed_at IS NULL;
            CREATE UNIQUE INDEX idx_workspace_primary
              ON project_workspaces(project_id) WHERE is_primary = 1 AND removed_at IS NULL;
            CREATE TABLE workspace_path_aliases (
              id INTEGER PRIMARY KEY,
              workspace_id TEXT NOT NULL REFERENCES project_workspaces(id) ON DELETE CASCADE,
              path TEXT NOT NULL,
              valid_from TEXT NOT NULL,
              valid_until TEXT NOT NULL
            );
            INSERT INTO project_workspaces (id, project_id, source_id, source_key, path, is_primary)
              SELECT 'primary:' || id, id, source_id, source_key, path, 1 FROM projects;
        "#,
    )?;
    add_column_if_missing(
        database,
        "threads",
        "current_workspace_id",
        "TEXT REFERENCES project_workspaces(id) ON DELETE SET NULL",
    )?;
    database.execute_batch(
        r#"
            UPDATE threads SET current_workspace_id = (
              SELECT id FROM project_workspaces AS w
              WHERE w.project_id = threads.project_id AND w.path = threads.cwd
                AND w.source_id IS threads.source_id AND w.is_primary = 1
            );
        "#,
    )
}

/// Persists execution reservations independently of turn snapshot synchronization.
fn create_execution_reservations(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE workspace_execution_reservations (
              id TEXT PRIMARY KEY,
              workspace_id TEXT NOT NULL REFERENCES project_workspaces(id) ON DELETE RESTRICT,
              project_id TEXT NOT NULL,
              source_id TEXT NOT NULL,
              cwd TEXT NOT NULL,
              thread_id TEXT,
              turn_id TEXT,
              state TEXT NOT NULL CHECK(state IN
                ('preparing', 'submitting', 'running', 'uncertain', 'completed')),
              acknowledged INTEGER NOT NULL DEFAULT 0,
              UNIQUE(source_id, thread_id)
            );
        "#,
    )
}

/// Retains execution evidence independently of mutable snapshots and workspace paths.
fn record_turn_workspaces(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS turn_workspace_contexts (
              source_id TEXT NOT NULL,
              thread_id TEXT NOT NULL,
              turn_id TEXT NOT NULL,
              project_id TEXT NOT NULL,
              workspace_id TEXT NOT NULL,
              cwd TEXT NOT NULL,
              PRIMARY KEY (thread_id, turn_id)
            );
            CREATE INDEX IF NOT EXISTS turn_workspace_contexts_thread
              ON turn_workspace_contexts(thread_id);
            CREATE TRIGGER IF NOT EXISTS delete_thread_workspace_contexts
              AFTER DELETE ON threads BEGIN
                DELETE FROM turn_workspace_contexts WHERE thread_id = OLD.id;
              END;
            INSERT OR IGNORE INTO turn_workspace_contexts
              (source_id, thread_id, turn_id, project_id, workspace_id, cwd)
              SELECT source_id, thread_id, turn_id, project_id, workspace_id, cwd
              FROM workspace_execution_reservations
              WHERE thread_id IS NOT NULL AND turn_id IS NOT NULL;
        "#,
    )
}

/// Separates generated rule-file state by physical location while retaining legacy rows.
fn scope_rule_files_to_workspaces(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE workspace_rule_file_states (
              project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
              generated_hash TEXT,
              generated_path TEXT,
              updated_at TEXT NOT NULL
            );
            INSERT INTO workspace_rule_file_states SELECT * FROM project_command_rule_file_states;
            DROP TABLE project_command_rule_file_states;
            ALTER TABLE workspace_rule_file_states RENAME TO project_command_rule_file_states;
            CREATE UNIQUE INDEX project_rule_file_location
              ON project_command_rule_file_states(project_id, COALESCE(generated_path, ''));
        "#,
    )
}

/// Stores workspace transitions separately from turn reservations and protects both locations.
fn create_transition_journal(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(r#"
            CREATE TABLE workspace_transitions (
              id TEXT PRIMARY KEY,
              thread_id TEXT NOT NULL UNIQUE REFERENCES threads(id) ON DELETE RESTRICT,
              project_id TEXT NOT NULL,
              source_id TEXT NOT NULL,
              from_workspace_id TEXT NOT NULL REFERENCES project_workspaces(id) ON DELETE RESTRICT,
              to_workspace_id TEXT NOT NULL REFERENCES project_workspaces(id) ON DELETE RESTRICT,
              from_path TEXT NOT NULL,
              to_path TEXT NOT NULL,
              state TEXT NOT NULL CHECK(state IN ('preparing', 'submitting', 'uncertain')),
              expectation_json TEXT,
              CHECK(state = 'preparing' OR expectation_json IS NOT NULL)
            );
            CREATE TRIGGER protect_transition_execution BEFORE INSERT ON workspace_execution_reservations
            WHEN EXISTS (SELECT 1 FROM workspace_transitions WHERE thread_id = NEW.thread_id
              OR from_workspace_id = NEW.workspace_id OR to_workspace_id = NEW.workspace_id)
            BEGIN SELECT RAISE(ABORT, 'Workspace has an unresolved transition.'); END;
            CREATE TRIGGER protect_transition_workspace BEFORE UPDATE OF path, source_id, source_key, project_id, removed_at
            ON project_workspaces
            WHEN (NEW.path IS NOT OLD.path OR NEW.source_id IS NOT OLD.source_id
              OR NEW.source_key IS NOT OLD.source_key OR NEW.project_id IS NOT OLD.project_id
              OR NEW.removed_at IS NOT OLD.removed_at) AND EXISTS
              (SELECT 1 FROM workspace_transitions WHERE from_workspace_id = OLD.id OR to_workspace_id = OLD.id)
            BEGIN SELECT RAISE(ABORT, 'Workspace has an unresolved transition.'); END;
            CREATE TRIGGER protect_transition_thread BEFORE UPDATE OF current_workspace_id, cwd, source_id, project_id
            ON threads
            WHEN (NEW.current_workspace_id IS NOT OLD.current_workspace_id OR NEW.cwd IS NOT OLD.cwd
              OR NEW.source_id IS NOT OLD.source_id OR NEW.project_id IS NOT OLD.project_id)
              AND EXISTS (SELECT 1 FROM workspace_transitions WHERE thread_id = OLD.id)
            BEGIN SELECT RAISE(ABORT, 'Thread has an unresolved workspace transition.'); END;
        "#)
}

/// Distinguishes maintenance reservations from submissions that prove per-turn execution context.
fn record_reservation_operation(database: &Connection) -> rusqlite::Result<()> {
    add_column_if_missing(
        database,
        "workspace_execution_reservations",
        "operation",
        "TEXT NOT NULL DEFAULT 'turn' CHECK(operation IN ('turn', 'review', 'compact', 'rollback'))",
    )
}

/// Extends durable reservations to catalog mutations without rewriting their identities.
fn allow_unconfirmed_executions(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(r#"
            CREATE TABLE workspace_execution_reservations_v34 (
              id TEXT PRIMARY KEY,
              workspace_id TEXT NOT NULL REFERENCES project_workspaces(id) ON DELETE RESTRICT,
              project_id TEXT NOT NULL,
              source_id TEXT NOT NULL,
              cwd TEXT NOT NULL,
              thread_id TEXT,
              turn_id TEXT,
              state TEXT NOT NULL CHECK(state IN
                ('preparing', 'submitting', 'running', 'uncertain', 'completed')),
              acknowledged INTEGER NOT NULL DEFAULT 0,
              operation TEXT NOT NULL DEFAULT 'turn' CHECK(operation IN
                ('turn', 'review', 'compact', 'rollback', 'archive', 'unarchive', 'delete')),
              UNIQUE(source_id, thread_id)
            );
            INSERT INTO workspace_execution_reservations_v34
              SELECT id, workspace_id, project_id, source_id, cwd, thread_id,
                turn_id, state, acknowledged, operation FROM workspace_execution_reservations;
            DROP TABLE workspace_execution_reservations;
            ALTER TABLE workspace_execution_reservations_v34 RENAME TO workspace_execution_reservations;
            CREATE TRIGGER protect_transition_execution BEFORE INSERT ON workspace_execution_reservations
            WHEN EXISTS (SELECT 1 FROM workspace_transitions WHERE thread_id = NEW.thread_id
              OR from_workspace_id = NEW.workspace_id OR to_workspace_id = NEW.workspace_id)
            BEGIN SELECT RAISE(ABORT, 'Workspace has an unresolved transition.'); END;
        "#)
}

/// Reserves repository creation and destination ownership before Git mutates them.
fn create_workspace_creation_journal(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(r#"
            CREATE TABLE workspace_creations (
              id TEXT PRIMARY KEY,
              workspace_id TEXT NOT NULL UNIQUE,
              project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
              source_id TEXT NOT NULL,
              primary_workspace_id TEXT NOT NULL REFERENCES project_workspaces(id) ON DELETE RESTRICT,
              project_path TEXT NOT NULL,
              repository_path TEXT NOT NULL,
              destination_path TEXT NOT NULL,
              start_json TEXT NOT NULL,
              state TEXT NOT NULL CHECK(state IN ('preparing', 'submitting', 'uncertain')),
              expected_head TEXT,
              expected_branch TEXT,
              git_confirmed INTEGER NOT NULL DEFAULT 0 CHECK(git_confirmed IN (0, 1)),
              UNIQUE(source_id, repository_path),
              UNIQUE(source_id, destination_path),
              CHECK(state = 'preparing' OR expected_head IS NOT NULL)
            );
            CREATE TRIGGER protect_creation_destination BEFORE INSERT ON project_workspaces
            WHEN EXISTS (SELECT 1 FROM workspace_creations
              WHERE source_id = NEW.source_id AND destination_path = NEW.path)
            BEGIN SELECT RAISE(ABORT, 'Workspace path has a pending creation.'); END;
            CREATE TRIGGER protect_creation_workspace BEFORE UPDATE OF path, source_id, source_key, project_id, removed_at
            ON project_workspaces
            WHEN (NEW.path IS NOT OLD.path OR NEW.source_id IS NOT OLD.source_id
              OR NEW.source_key IS NOT OLD.source_key OR NEW.project_id IS NOT OLD.project_id
              OR NEW.removed_at IS NOT OLD.removed_at) AND EXISTS
              (SELECT 1 FROM workspace_creations WHERE primary_workspace_id = OLD.id
                OR (source_id = NEW.source_id AND destination_path = NEW.path))
            BEGIN SELECT RAISE(ABORT, 'Workspace has a pending creation.'); END;
        "#)
}

/// Adds display metadata without changing any workspace or thread association.
fn name_existing_workspaces(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            ALTER TABLE project_workspaces ADD COLUMN name TEXT;
            ALTER TABLE workspace_creations ADD COLUMN name TEXT;
        "#,
    )?;
    set_workspace_names(database)
}

/// Keeps automatic storage intent stable across settings edits and creation recovery.
fn record_workspace_root(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch("ALTER TABLE workspace_creations ADD COLUMN root_path TEXT")
}

/// Adds the persistent project-level goal catalogue.
fn create_project_goals(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS project_goals (
              id TEXT PRIMARY KEY,
              project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
              name TEXT NOT NULL,
              objective TEXT NOT NULL,
              token_budget INTEGER,
              status TEXT NOT NULL DEFAULT 'draft' CHECK (
                status IN (
                  'draft', 'active', 'paused', 'blocked',
                  'usageLimited', 'budgetLimited', 'complete', 'error'
                )
              ),
              is_archived INTEGER NOT NULL DEFAULT 0 CHECK (is_archived IN (0, 1)),
              source_id TEXT,
              thread_id TEXT,
              workspace_id TEXT,
              cwd TEXT,
              tokens_used INTEGER NOT NULL DEFAULT 0,
              time_used_seconds INTEGER NOT NULL DEFAULT 0,
              launched_at TEXT,
              paused_at TEXT,
              completed_at TEXT,
              archived_at TEXT,
              last_synced_at TEXT,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_project_goals_project_catalogue
              ON project_goals(project_id, is_archived, updated_at DESC);

            CREATE UNIQUE INDEX IF NOT EXISTS idx_project_goals_live_thread
              ON project_goals(thread_id)
              WHERE thread_id IS NOT NULL
                AND is_archived = 0
                AND status IN ('active', 'paused');
        "#,
    )
}

/// Adds log categories and classifies the two historical performance messages.
fn classify_performance_logs(database: &Connection) -> rusqlite::Result<()> {
    if !table_exists(database, "logs")? {
        return Ok(());
    }
    add_column_if_missing(database, "logs", "category", "TEXT")?;
    database.execute_batch(
        r#"
            CREATE INDEX IF NOT EXISTS idx_logs_category_created
            ON logs(category, created_at DESC, id DESC);
        "#,
    )?;
    database
        .execute(
            r#"
            UPDATE logs
            SET category = 'performanceSlowdown'
            WHERE category IS NULL
              AND type = 'warning'
              AND message IN (?, ?)
        "#,
            [
                "Performance slowdown detected",
                "Ralentissement de performance détecté",
            ],
        )
        .map(drop)
}

/// Preserves the previous UI limit while introducing explicit workspace concurrency.
fn preserve_command_execution_mode(database: &Connection) -> rusqlite::Result<()> {
    if !table_exists(database, "project_commands")? {
        return Ok(());
    }
    add_column_if_missing(
        database,
        "project_commands",
        "execution_mode",
        "TEXT NOT NULL DEFAULT 'project' CHECK (execution_mode IN ('project', 'workspace', 'parallel'))",
    )?;
    database.execute_batch(
        r#"
            UPDATE project_commands
            SET execution_mode = CASE WHEN allow_parallel = 1 THEN 'parallel' ELSE 'project' END
        "#,
    )
}

/// Adds durable debugger data without tying captured contexts to mutable catalogue rows.
fn create_debug_configurations(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(r#"
            CREATE TABLE IF NOT EXISTS debug_configurations (
              id TEXT PRIMARY KEY,
              context_key TEXT NOT NULL,
              data_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS debug_configurations_context ON debug_configurations(context_key);
            CREATE TABLE IF NOT EXISTS debug_breakpoints (
              context_key TEXT NOT NULL,
              id TEXT NOT NULL,
              data_json TEXT NOT NULL,
              PRIMARY KEY (context_key, id)
            );
            CREATE TABLE IF NOT EXISTS debug_watches (
              expression TEXT PRIMARY KEY,
              position INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS debug_imports (
              name TEXT PRIMARY KEY
            );
        "#)
}

/// Retains presentation choices across message refreshes and deletes them with their thread.
fn create_message_rendering(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS message_rendering (
              thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
              source_key TEXT NOT NULL,
              turn_id TEXT NOT NULL,
              item_id TEXT NOT NULL,
              markdown INTEGER CHECK (markdown IN (0, 1)),
              math INTEGER CHECK (math IN (0, 1)),
              PRIMARY KEY (thread_id, source_key, turn_id, item_id)
            );
        "#,
    )
}

/// Uses the historical basename rule without interpreting another source's paths.
fn set_workspace_names(database: &Connection) -> rusqlite::Result<()> {
    let mut list =
        database.prepare("SELECT id, path FROM project_workspaces WHERE is_primary = 0")?;
    let workspaces = list
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut update = database.prepare("UPDATE project_workspaces SET name = ?1 WHERE id = ?2")?;
    for (id, path) in workspaces {
        let name = path
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default();
        let name = if name.is_empty() { &path } else { name };
        update.execute((name, id))?;
    }
    Ok(())
}
