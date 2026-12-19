use rusqlite::Connection;

use super::add_column_if_missing;

/// Applies one numbered step from the original SQLite cache migrations.
pub(super) fn apply(database: &Connection, version: i64) -> rusqlite::Result<()> {
    match version {
        19 => cache_models(database),
        20 => create_command_rules(database),
        21 => create_project_tree(database),
        22 => add_group_colors(database),
        23 => create_thread_usage_history(database),
        24 => create_rate_limit_history(database),
        25 => index_thread_usage(database),
        26 => create_collaboration_events(database),
        27 => add_agent_source(database),
        _ => unreachable!("version outside this migration group"),
    }
}

/// Creates the source-scoped model capability cache.
fn cache_models(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS model_catalogs (
              source_id TEXT PRIMARY KEY REFERENCES sources(id) ON DELETE CASCADE,
              models_json TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );
        "#,
    )
}

/// Adds OpenCodexUI-managed project command authorization rules.
fn create_command_rules(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS project_command_rules (
              id TEXT PRIMARY KEY,
              project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
              name TEXT NOT NULL,
              pattern_json TEXT NOT NULL,
              decision TEXT NOT NULL CHECK (decision IN ('allow', 'prompt', 'forbidden')),
              justification TEXT,
              match_examples_json TEXT NOT NULL,
              not_match_examples_json TEXT NOT NULL,
              enabled INTEGER NOT NULL DEFAULT 1,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_project_command_rules_project
              ON project_command_rules(project_id, created_at ASC);

            CREATE TABLE IF NOT EXISTS project_command_rule_file_states (
              project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
              generated_hash TEXT,
              generated_path TEXT,
              updated_at TEXT NOT NULL
            );
        "#,
    )
}

/// Adds the OpenCodexUI-only mixed project tree used for project groups.
fn create_project_tree(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS project_groups (
              id TEXT PRIMARY KEY,
              name TEXT NOT NULL,
              color TEXT NOT NULL DEFAULT 'blue',
              is_collapsed INTEGER NOT NULL DEFAULT 1,
              created_at TEXT NOT NULL,
              updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS project_tree_items (
              item_type TEXT NOT NULL CHECK (item_type IN ('group', 'project')),
              group_id TEXT UNIQUE REFERENCES project_groups(id) ON DELETE CASCADE,
              project_id TEXT UNIQUE REFERENCES projects(id) ON DELETE CASCADE,
              parent_group_id TEXT REFERENCES project_groups(id) ON DELETE CASCADE,
              sort_order INTEGER NOT NULL,
              CHECK (
                (item_type = 'group' AND group_id IS NOT NULL AND project_id IS NULL)
                OR
                (item_type = 'project' AND project_id IS NOT NULL AND group_id IS NULL)
              )
            );

            CREATE INDEX IF NOT EXISTS idx_project_tree_items_parent_order
              ON project_tree_items(parent_group_id, sort_order);
        "#,
    )?;
    database.execute_batch(
        r#"
            WITH project_order AS (
              SELECT projects.id,
                COALESCE(NULLIF(MAX(
                  MAX(COALESCE(threads.updated_at, '')),
                  MAX(COALESCE(turns.completed_at, '')),
                  MAX(COALESCE(turns.started_at, ''))
                ), ''), projects.created_at) AS edited_at,
                projects.path
              FROM projects
              LEFT JOIN threads ON threads.project_id = projects.id
              LEFT JOIN turns ON turns.thread_id = threads.id
              GROUP BY projects.id
            )
            INSERT INTO project_tree_items (item_type, project_id, parent_group_id, sort_order)
            SELECT 'project', id, NULL, ROW_NUMBER() OVER (ORDER BY edited_at DESC, path ASC) - 1
            FROM project_order WHERE true
            ON CONFLICT(project_id) DO NOTHING;
        "#,
    )
}

/// Adds a default color to groups created before color was stored.
fn add_group_colors(database: &Connection) -> rusqlite::Result<()> {
    add_column_if_missing(
        database,
        "project_groups",
        "color",
        "TEXT NOT NULL DEFAULT 'blue'",
    )
}

/// Adds historical token usage snapshots and per-turn execution metadata.
fn create_thread_usage_history(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS thread_token_usage_snapshots (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              source_id TEXT NOT NULL,
              thread_id TEXT NOT NULL,
              turn_id TEXT NOT NULL,
              observed_at TEXT NOT NULL,
              total_total_tokens INTEGER NOT NULL,
              total_input_tokens INTEGER NOT NULL,
              total_cached_input_tokens INTEGER NOT NULL,
              total_output_tokens INTEGER NOT NULL,
              total_reasoning_output_tokens INTEGER NOT NULL,
              last_total_tokens INTEGER NOT NULL,
              last_input_tokens INTEGER NOT NULL,
              last_cached_input_tokens INTEGER NOT NULL,
              last_output_tokens INTEGER NOT NULL,
              last_reasoning_output_tokens INTEGER NOT NULL,
              model_context_window INTEGER,
              model TEXT,
              reasoning_effort TEXT,
              service_tier TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_token_usage_snapshots_thread_time
              ON thread_token_usage_snapshots(source_id, thread_id, observed_at, id);
            CREATE INDEX IF NOT EXISTS idx_token_usage_snapshots_turn_time
              ON thread_token_usage_snapshots(source_id, thread_id, turn_id, observed_at, id);

            CREATE TABLE IF NOT EXISTS turn_execution_metadata (
              source_id TEXT NOT NULL,
              thread_id TEXT NOT NULL,
              turn_id TEXT NOT NULL,
              requested_model TEXT,
              effective_model TEXT,
              requested_reasoning_effort TEXT,
              effective_reasoning_effort TEXT,
              service_tier TEXT,
              first_observed_at TEXT NOT NULL,
              updated_at TEXT NOT NULL,
              PRIMARY KEY(source_id, thread_id, turn_id)
            );

            CREATE INDEX IF NOT EXISTS idx_turn_execution_metadata_thread
              ON turn_execution_metadata(source_id, thread_id, turn_id);
        "#,
    )
}

/// Adds source-scoped historical Codex rate-limit snapshots.
fn create_rate_limit_history(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS usage_rate_limit_snapshots (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              source_id TEXT NOT NULL,
              observed_at TEXT NOT NULL,
              origin TEXT NOT NULL,
              reason TEXT NOT NULL,
              fingerprint TEXT NOT NULL,
              payload_json TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_usage_rate_limit_snapshots_source_time
              ON usage_rate_limit_snapshots(source_id, observed_at, id);
        "#,
    )
}

/// Adds the source-wide index needed by usage history queries.
fn index_thread_usage(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE INDEX IF NOT EXISTS idx_token_usage_snapshots_source_time
            ON thread_token_usage_snapshots(source_id, observed_at, id);
        "#,
    )
}

/// Adds source-aware normalized collaboration event persistence.
fn create_collaboration_events(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS collaboration_events (
              sequence INTEGER PRIMARY KEY AUTOINCREMENT,
              id TEXT NOT NULL,
              source_id TEXT NOT NULL,
              thread_id TEXT NOT NULL,
              turn_id TEXT,
              call_id TEXT,
              action TEXT NOT NULL,
              tool_name TEXT,
              sender_thread_id TEXT,
              sender_agent_path TEXT,
              receiver_thread_ids_json TEXT NOT NULL,
              receiver_agent_paths_json TEXT NOT NULL,
              prompt TEXT,
              result TEXT,
              task_name TEXT,
              model TEXT,
              reasoning_effort TEXT,
              agent_role TEXT,
              fork_turns_json TEXT,
              status TEXT NOT NULL,
              target_agent_statuses_json TEXT NOT NULL,
              evidence_json TEXT NOT NULL,
              first_observed_at TEXT NOT NULL,
              updated_at TEXT NOT NULL,
              UNIQUE(source_id, id)
            );

            CREATE INDEX IF NOT EXISTS idx_collaboration_events_source_observed
              ON collaboration_events(source_id, first_observed_at, sequence);
            CREATE INDEX IF NOT EXISTS idx_collaboration_events_source_thread
              ON collaboration_events(source_id, thread_id, first_observed_at, sequence);
            CREATE INDEX IF NOT EXISTS idx_collaboration_events_source_sender
              ON collaboration_events(source_id, sender_thread_id, first_observed_at, sequence);
            CREATE INDEX IF NOT EXISTS idx_collaboration_events_source_call
              ON collaboration_events(source_id, call_id);
        "#,
    )
}

/// Persists structured Codex sub-agent source metadata on thread summaries.
fn add_agent_source(database: &Connection) -> rusqlite::Result<()> {
    add_column_if_missing(database, "threads", "sub_agent_source_json", "TEXT")
}
