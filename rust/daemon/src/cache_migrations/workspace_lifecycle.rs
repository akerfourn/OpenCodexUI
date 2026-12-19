use rusqlite::Connection;

use super::{add_column_if_missing, table_exists};

/// Applies one numbered step from the original SQLite cache migrations.
pub(super) fn apply(database: &Connection, version: i64) -> rusqlite::Result<()> {
    match version {
        43 => create_workspace_removal_journal(database),
        44 => track_thread_relocations(database),
        45 => create_workspace_move_journal(database),
        46 => add_workspace_progress(database),
        47 => keep_primary_workspaces_active(database),
        48 => reserve_primary_moves(database),
        49 => organize_project_commands(database),
        50 => allow_imported_workspace_moves(database),
        51 => record_workspace_changes(database),
        52 => register_command_groups(database),
        _ => unreachable!("version outside this migration group"),
    }
}

/// Journals physical removals and prevents conflicting executions or identity changes.
fn create_workspace_removal_journal(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(r#"
            ALTER TABLE project_workspaces ADD COLUMN compose_used INTEGER NOT NULL DEFAULT 0 CHECK(compose_used IN (0, 1));
            CREATE TABLE workspace_removals (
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
              UNIQUE(source_id, repository_path)
            );
            CREATE TRIGGER protect_removal_execution BEFORE INSERT ON workspace_execution_reservations
            WHEN EXISTS (SELECT 1 FROM workspace_removals WHERE workspace_id = NEW.workspace_id)
            BEGIN SELECT RAISE(ABORT, 'Workspace has a pending removal.'); END;
            CREATE TRIGGER protect_removal_transition BEFORE INSERT ON workspace_transitions
            WHEN EXISTS (SELECT 1 FROM workspace_removals
              WHERE workspace_id IN (NEW.from_workspace_id, NEW.to_workspace_id))
            BEGIN SELECT RAISE(ABORT, 'Workspace has a pending removal.'); END;
            CREATE TRIGGER protect_removal_creation BEFORE INSERT ON workspace_creations
            WHEN EXISTS (SELECT 1 FROM workspace_removals
              WHERE source_id = NEW.source_id AND repository_path = NEW.repository_path)
            BEGIN SELECT RAISE(ABORT, 'Repository has a pending workspace removal.'); END;
            CREATE TRIGGER protect_creation_removal BEFORE INSERT ON workspace_removals
            WHEN EXISTS (SELECT 1 FROM workspace_creations
              WHERE source_id = NEW.source_id AND repository_path = NEW.repository_path)
            BEGIN SELECT RAISE(ABORT, 'Repository has a pending workspace creation.'); END;
            CREATE TRIGGER protect_removal_workspace BEFORE UPDATE OF path, source_id, source_key, project_id, removed_at
            ON project_workspaces
            WHEN (NEW.path IS NOT OLD.path OR NEW.source_id IS NOT OLD.source_id
              OR NEW.source_key IS NOT OLD.source_key OR NEW.project_id IS NOT OLD.project_id
              OR NEW.removed_at IS NOT OLD.removed_at)
              AND EXISTS (SELECT 1 FROM workspace_removals
                WHERE workspace_id = OLD.id OR primary_workspace_id = OLD.id
                  OR (source_id = NEW.source_id AND workspace_path = NEW.path))
            BEGIN SELECT RAISE(ABORT, 'Workspace has a pending removal.'); END;
            CREATE TRIGGER protect_removal_path BEFORE INSERT ON project_workspaces
            WHEN EXISTS (SELECT 1 FROM workspace_removals
              WHERE source_id = NEW.source_id AND workspace_path = NEW.path)
            BEGIN SELECT RAISE(ABORT, 'Workspace path has a pending removal.'); END;
            CREATE TRIGGER protect_removal_thread BEFORE UPDATE OF current_workspace_id ON threads
            WHEN NEW.current_workspace_id IS NOT OLD.current_workspace_id AND EXISTS
              (SELECT 1 FROM workspace_removals WHERE workspace_id IN (NEW.current_workspace_id, OLD.current_workspace_id))
            BEGIN SELECT RAISE(ABORT, 'Workspace has a pending removal.'); END;
        "#)
}

/// Retains required conversation policy reloads across metadata relocation and restarts.
fn track_thread_relocations(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE workspace_thread_relocations (
              thread_id TEXT PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
              workspace_id TEXT NOT NULL REFERENCES project_workspaces(id) ON DELETE CASCADE,
              previous_path TEXT NOT NULL
            );
        "#,
    )
}

/// Normalizes Windows source keys without weakening case-sensitive POSIX ownership.
fn create_workspace_move_journal(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(r#"
            CREATE TABLE workspace_moves (
              id TEXT PRIMARY KEY,
              workspace_id TEXT NOT NULL UNIQUE REFERENCES project_workspaces(id) ON DELETE RESTRICT,
              project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
              source_id TEXT NOT NULL,
              primary_workspace_id TEXT NOT NULL REFERENCES project_workspaces(id) ON DELETE RESTRICT,
              project_path TEXT NOT NULL, workspace_path TEXT NOT NULL, destination_path TEXT NOT NULL,
              repository_path TEXT NOT NULL, git_directory TEXT NOT NULL, root_path TEXT,
              expected_head TEXT NOT NULL, expected_branch TEXT,
              state TEXT NOT NULL CHECK(state IN ('preparing', 'submitting', 'uncertain')),
              git_exit_code INTEGER,
              UNIQUE(source_id, repository_path), UNIQUE(source_id, destination_path)
            );
            CREATE TRIGGER protect_move_execution BEFORE INSERT ON workspace_execution_reservations
            WHEN EXISTS (SELECT 1 FROM workspace_moves WHERE workspace_id = NEW.workspace_id)
            BEGIN SELECT RAISE(ABORT, 'Workspace has a pending move.'); END;
            CREATE TRIGGER protect_move_transition BEFORE INSERT ON workspace_transitions
            WHEN EXISTS (SELECT 1 FROM workspace_moves WHERE workspace_id IN (NEW.from_workspace_id, NEW.to_workspace_id))
            BEGIN SELECT RAISE(ABORT, 'Workspace has a pending move.'); END;
            CREATE TRIGGER protect_move_thread BEFORE UPDATE OF current_workspace_id ON threads
            WHEN NEW.current_workspace_id IS NOT OLD.current_workspace_id AND EXISTS
              (SELECT 1 FROM workspace_moves WHERE workspace_id IN (NEW.current_workspace_id, OLD.current_workspace_id))
            BEGIN SELECT RAISE(ABORT, 'Workspace has a pending move.'); END;
            CREATE TRIGGER protect_move_workspace BEFORE UPDATE OF path, source_id, source_key, project_id, removed_at ON project_workspaces
            WHEN (NEW.path IS NOT OLD.path OR NEW.source_id IS NOT OLD.source_id OR NEW.source_key IS NOT OLD.source_key
              OR NEW.project_id IS NOT OLD.project_id OR NEW.removed_at IS NOT OLD.removed_at)
              AND EXISTS (SELECT 1 FROM workspace_moves WHERE workspace_id = OLD.id OR primary_workspace_id = OLD.id
                OR (source_id = NEW.source_id AND (CASE WHEN substr(NEW.path, 1, 1) = '/' THEN NEW.path ELSE lower(replace(NEW.path, '/', char(92))) END) IN ((CASE WHEN substr(workspace_path, 1, 1) = '/' THEN workspace_path ELSE lower(replace(workspace_path, '/', char(92))) END), (CASE WHEN substr(destination_path, 1, 1) = '/' THEN destination_path ELSE lower(replace(destination_path, '/', char(92))) END))))
            BEGIN SELECT RAISE(ABORT, 'Workspace has a pending move.'); END;
            CREATE TRIGGER protect_move_path BEFORE INSERT ON project_workspaces
            WHEN EXISTS (SELECT 1 FROM workspace_moves WHERE source_id = NEW.source_id
              AND (CASE WHEN substr(NEW.path, 1, 1) = '/' THEN NEW.path ELSE lower(replace(NEW.path, '/', char(92))) END) IN ((CASE WHEN substr(workspace_path, 1, 1) = '/' THEN workspace_path ELSE lower(replace(workspace_path, '/', char(92))) END), (CASE WHEN substr(destination_path, 1, 1) = '/' THEN destination_path ELSE lower(replace(destination_path, '/', char(92))) END)))
            BEGIN SELECT RAISE(ABORT, 'Workspace path has a pending move.'); END;
            CREATE TRIGGER protect_move_identity BEFORE INSERT ON workspace_moves
            WHEN NOT EXISTS (SELECT 1 FROM project_workspaces w JOIN project_workspaces p ON p.id = NEW.primary_workspace_id
              WHERE w.id = NEW.workspace_id AND w.project_id = NEW.project_id AND w.source_id = NEW.source_id
                AND w.path = NEW.workspace_path AND w.is_primary = 0 AND w.managed = 1 AND w.removed_at IS NULL
                AND p.project_id = NEW.project_id AND p.source_id = NEW.source_id AND p.path = NEW.project_path
                AND p.is_primary = 1 AND p.removed_at IS NULL)
              OR EXISTS (SELECT 1 FROM workspace_execution_reservations WHERE workspace_id = NEW.workspace_id)
              OR EXISTS (SELECT 1 FROM workspace_transitions WHERE NEW.workspace_id IN (from_workspace_id, to_workspace_id))
              OR EXISTS (SELECT 1 FROM project_workspaces WHERE source_id = NEW.source_id AND removed_at IS NULL
                AND (CASE WHEN substr(path, 1, 1) = '/' THEN path ELSE lower(replace(path, '/', char(92))) END) = (CASE WHEN substr(NEW.destination_path, 1, 1) = '/' THEN NEW.destination_path ELSE lower(replace(NEW.destination_path, '/', char(92))) END))
            BEGIN SELECT RAISE(ABORT, 'Move identity is unavailable, occupied or reserved.'); END;
            CREATE TRIGGER protect_move_repository BEFORE INSERT ON workspace_moves
            WHEN EXISTS (SELECT 1 FROM workspace_moves WHERE source_id = NEW.source_id
              AND ((CASE WHEN substr(repository_path, 1, 1) = '/' THEN repository_path ELSE lower(replace(repository_path, '/', char(92))) END) = (CASE WHEN substr(NEW.repository_path, 1, 1) = '/' THEN NEW.repository_path ELSE lower(replace(NEW.repository_path, '/', char(92))) END)
                OR (CASE WHEN substr(destination_path, 1, 1) = '/' THEN destination_path ELSE lower(replace(destination_path, '/', char(92))) END) = (CASE WHEN substr(NEW.destination_path, 1, 1) = '/' THEN NEW.destination_path ELSE lower(replace(NEW.destination_path, '/', char(92))) END)))
              OR EXISTS (SELECT 1 FROM workspace_creations WHERE source_id = NEW.source_id
                AND (project_id = NEW.project_id OR (CASE WHEN substr(repository_path, 1, 1) = '/' THEN repository_path ELSE lower(replace(repository_path, '/', char(92))) END) = (CASE WHEN substr(NEW.repository_path, 1, 1) = '/' THEN NEW.repository_path ELSE lower(replace(NEW.repository_path, '/', char(92))) END)
                  OR (CASE WHEN substr(destination_path, 1, 1) = '/' THEN destination_path ELSE lower(replace(destination_path, '/', char(92))) END) = (CASE WHEN substr(NEW.destination_path, 1, 1) = '/' THEN NEW.destination_path ELSE lower(replace(NEW.destination_path, '/', char(92))) END)))
              OR EXISTS (SELECT 1 FROM workspace_removals WHERE source_id = NEW.source_id
                AND (project_id = NEW.project_id OR (CASE WHEN substr(repository_path, 1, 1) = '/' THEN repository_path ELSE lower(replace(repository_path, '/', char(92))) END) = (CASE WHEN substr(NEW.repository_path, 1, 1) = '/' THEN NEW.repository_path ELSE lower(replace(NEW.repository_path, '/', char(92))) END)
                  OR (CASE WHEN substr(workspace_path, 1, 1) = '/' THEN workspace_path ELSE lower(replace(workspace_path, '/', char(92))) END) = (CASE WHEN substr(NEW.destination_path, 1, 1) = '/' THEN NEW.destination_path ELSE lower(replace(NEW.destination_path, '/', char(92))) END)))
            BEGIN SELECT RAISE(ABORT, 'Repository or destination has a pending lifecycle operation.'); END;
            CREATE TRIGGER protect_move_creation BEFORE INSERT ON workspace_creations
            WHEN EXISTS (SELECT 1 FROM workspace_moves WHERE source_id = NEW.source_id
              AND (project_id = NEW.project_id OR (CASE WHEN substr(repository_path, 1, 1) = '/' THEN repository_path ELSE lower(replace(repository_path, '/', char(92))) END) = (CASE WHEN substr(NEW.repository_path, 1, 1) = '/' THEN NEW.repository_path ELSE lower(replace(NEW.repository_path, '/', char(92))) END)
                OR (CASE WHEN substr(NEW.destination_path, 1, 1) = '/' THEN NEW.destination_path ELSE lower(replace(NEW.destination_path, '/', char(92))) END) IN ((CASE WHEN substr(destination_path, 1, 1) = '/' THEN destination_path ELSE lower(replace(destination_path, '/', char(92))) END), (CASE WHEN substr(workspace_path, 1, 1) = '/' THEN workspace_path ELSE lower(replace(workspace_path, '/', char(92))) END))))
            BEGIN SELECT RAISE(ABORT, 'Repository or destination has a pending move.'); END;
            CREATE TRIGGER protect_move_removal BEFORE INSERT ON workspace_removals
            WHEN EXISTS (SELECT 1 FROM workspace_moves WHERE source_id = NEW.source_id
              AND (project_id = NEW.project_id OR (CASE WHEN substr(repository_path, 1, 1) = '/' THEN repository_path ELSE lower(replace(repository_path, '/', char(92))) END) = (CASE WHEN substr(NEW.repository_path, 1, 1) = '/' THEN NEW.repository_path ELSE lower(replace(NEW.repository_path, '/', char(92))) END)))
            BEGIN SELECT RAISE(ABORT, 'Repository has a pending move.'); END;
        "#)
}

/// Adds manual work progress while retaining every existing workspace as active.
fn add_workspace_progress(database: &Connection) -> rusqlite::Result<()> {
    add_column_if_missing(
        database,
        "project_workspaces",
        "work_status",
        "TEXT NOT NULL DEFAULT 'active' CHECK(work_status IN ('active', 'completed'))",
    )?;
    add_column_if_missing(
        database,
        "project_workspaces",
        "completed_at",
        r#"
            TEXT CHECK(
            (work_status = 'active' AND completed_at IS NULL)
            OR (work_status = 'completed' AND completed_at IS NOT NULL))
        "#,
    )
}

/// Makes principal workspaces permanent without changing identities, files or conversation history.
fn keep_primary_workspaces_active(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(r#"
            UPDATE project_workspaces SET work_status = 'active', completed_at = NULL
              WHERE is_primary = 1;

            CREATE TRIGGER IF NOT EXISTS primary_workspace_status_insert
            BEFORE INSERT ON project_workspaces
            WHEN NEW.is_primary = 1 AND (NEW.work_status <> 'active' OR NEW.completed_at IS NOT NULL)
            BEGIN
              SELECT RAISE(ABORT, 'Primary workspaces must remain active without a completion date.');
            END;

            CREATE TRIGGER IF NOT EXISTS primary_workspace_status_update
            BEFORE UPDATE OF is_primary, work_status, completed_at ON project_workspaces
            WHEN NEW.is_primary = 1 AND (NEW.work_status <> 'active' OR NEW.completed_at IS NOT NULL)
            BEGIN
              SELECT RAISE(ABORT, 'Primary workspaces must remain active without a completion date.');
            END;
        "#)
}

/// Canonicalizes source paths only for comparison, preserving case sensitivity on POSIX sources.
fn reserve_primary_moves(database: &Connection) -> rusqlite::Result<()> {
    add_column_if_missing(
        database,
        "workspace_moves",
        "primary_snapshot",
        "TEXT CHECK(primary_snapshot IS NULL OR json_valid(primary_snapshot))",
    )?;
    database.execute_batch(r#"
            DROP TRIGGER protect_move_identity;
              CREATE TRIGGER protect_move_identity BEFORE INSERT ON workspace_moves
              WHEN NOT EXISTS (SELECT 1 FROM project_workspaces w JOIN project_workspaces p ON p.id = NEW.primary_workspace_id
                WHERE w.id = NEW.workspace_id AND w.project_id = NEW.project_id AND w.source_id = NEW.source_id
                  AND w.path = NEW.workspace_path AND w.removed_at IS NULL
                  AND ((NEW.primary_snapshot IS NULL AND w.is_primary = 0 AND w.managed = 1)
                    OR (NEW.primary_snapshot IS NOT NULL AND w.is_primary = 1 AND w.id = p.id))
                  AND p.project_id = NEW.project_id AND p.source_id = NEW.source_id AND p.path = NEW.project_path
                  AND p.is_primary = 1 AND p.removed_at IS NULL)
                OR EXISTS (SELECT 1 FROM workspace_execution_reservations r JOIN project_workspaces w ON w.id = r.workspace_id
                  WHERE w.id = NEW.workspace_id OR (NEW.primary_snapshot IS NOT NULL AND w.project_id = NEW.project_id))
                OR EXISTS (SELECT 1 FROM workspace_transitions t JOIN project_workspaces w
                  ON w.id IN (t.from_workspace_id, t.to_workspace_id)
                  WHERE w.id = NEW.workspace_id OR (NEW.primary_snapshot IS NOT NULL AND w.project_id = NEW.project_id))
                OR EXISTS (SELECT 1 FROM project_workspaces WHERE source_id = NEW.source_id AND removed_at IS NULL
                  AND (CASE WHEN substr(path,1,1)='/' THEN path ELSE lower(replace(path,'/',char(92))) END)
                    = (CASE WHEN substr(NEW.destination_path,1,1)='/' THEN NEW.destination_path ELSE lower(replace(NEW.destination_path,'/',char(92))) END))
              BEGIN SELECT RAISE(ABORT, 'Move identity is unavailable, occupied or reserved.'); END;

              CREATE TRIGGER IF NOT EXISTS protect_primary_move_execution BEFORE INSERT ON workspace_execution_reservations
              WHEN EXISTS (SELECT 1 FROM workspace_moves m JOIN project_workspaces w ON w.project_id = m.project_id
                WHERE m.primary_snapshot IS NOT NULL AND w.id = NEW.workspace_id)
              BEGIN SELECT RAISE(ABORT, 'Project has a pending primary move.'); END;
              CREATE TRIGGER IF NOT EXISTS protect_primary_move_transition BEFORE INSERT ON workspace_transitions
              WHEN EXISTS (SELECT 1 FROM workspace_moves m JOIN project_workspaces w ON w.project_id = m.project_id
                WHERE m.primary_snapshot IS NOT NULL AND w.id IN (NEW.from_workspace_id, NEW.to_workspace_id))
              BEGIN SELECT RAISE(ABORT, 'Project has a pending primary move.'); END;
              CREATE TRIGGER IF NOT EXISTS protect_primary_move_thread BEFORE UPDATE OF current_workspace_id ON threads
              WHEN NEW.current_workspace_id IS NOT OLD.current_workspace_id AND EXISTS
                (SELECT 1 FROM workspace_moves m JOIN project_workspaces w ON w.project_id = m.project_id
                  WHERE m.primary_snapshot IS NOT NULL AND w.id IN (OLD.current_workspace_id, NEW.current_workspace_id))
              BEGIN SELECT RAISE(ABORT, 'Project has a pending primary move.'); END;
              CREATE TRIGGER IF NOT EXISTS protect_primary_move_workspace BEFORE UPDATE OF path, source_id, source_key, project_id, removed_at ON project_workspaces
              WHEN EXISTS (SELECT 1 FROM workspace_moves WHERE primary_snapshot IS NOT NULL AND project_id = OLD.project_id)
                AND (NEW.path IS NOT OLD.path OR NEW.source_id IS NOT OLD.source_id OR NEW.project_id IS NOT OLD.project_id
                  OR NEW.source_key IS NOT OLD.source_key OR NEW.removed_at IS NOT OLD.removed_at)
              BEGIN SELECT RAISE(ABORT, 'Project has a pending primary move.'); END;
              CREATE TRIGGER IF NOT EXISTS protect_primary_move_catalog BEFORE INSERT ON project_workspaces
              WHEN EXISTS (SELECT 1 FROM workspace_moves WHERE primary_snapshot IS NOT NULL
                AND (project_id = NEW.project_id OR (source_id = NEW.source_id
                  AND (((CASE WHEN substr(NEW.path,1,1)='/' THEN rtrim(NEW.path,'/') ELSE lower(rtrim(replace(NEW.path,'/',char(92)),char(92))) END) = (CASE WHEN substr(workspace_path,1,1)='/' THEN rtrim(workspace_path,'/') ELSE lower(rtrim(replace(workspace_path,'/',char(92)),char(92))) END) OR instr((CASE WHEN substr(NEW.path,1,1)='/' THEN rtrim(NEW.path,'/') ELSE lower(rtrim(replace(NEW.path,'/',char(92)),char(92))) END), (CASE WHEN substr(workspace_path,1,1)='/' THEN rtrim(workspace_path,'/') ELSE lower(rtrim(replace(workspace_path,'/',char(92)),char(92))) END) || (CASE WHEN substr(workspace_path,1,1)='/' THEN '/' ELSE char(92) END)) = 1
            OR instr((CASE WHEN substr(workspace_path,1,1)='/' THEN rtrim(workspace_path,'/') ELSE lower(rtrim(replace(workspace_path,'/',char(92)),char(92))) END), (CASE WHEN substr(NEW.path,1,1)='/' THEN rtrim(NEW.path,'/') ELSE lower(rtrim(replace(NEW.path,'/',char(92)),char(92))) END) || (CASE WHEN substr(workspace_path,1,1)='/' THEN '/' ELSE char(92) END)) = 1) OR ((CASE WHEN substr(NEW.path,1,1)='/' THEN rtrim(NEW.path,'/') ELSE lower(rtrim(replace(NEW.path,'/',char(92)),char(92))) END) = (CASE WHEN substr(destination_path,1,1)='/' THEN rtrim(destination_path,'/') ELSE lower(rtrim(replace(destination_path,'/',char(92)),char(92))) END) OR instr((CASE WHEN substr(NEW.path,1,1)='/' THEN rtrim(NEW.path,'/') ELSE lower(rtrim(replace(NEW.path,'/',char(92)),char(92))) END), (CASE WHEN substr(destination_path,1,1)='/' THEN rtrim(destination_path,'/') ELSE lower(rtrim(replace(destination_path,'/',char(92)),char(92))) END) || (CASE WHEN substr(destination_path,1,1)='/' THEN '/' ELSE char(92) END)) = 1
            OR instr((CASE WHEN substr(destination_path,1,1)='/' THEN rtrim(destination_path,'/') ELSE lower(rtrim(replace(destination_path,'/',char(92)),char(92))) END), (CASE WHEN substr(NEW.path,1,1)='/' THEN rtrim(NEW.path,'/') ELSE lower(rtrim(replace(NEW.path,'/',char(92)),char(92))) END) || (CASE WHEN substr(destination_path,1,1)='/' THEN '/' ELSE char(92) END)) = 1)))))
              BEGIN SELECT RAISE(ABORT, 'Project has a pending primary move.'); END;
              CREATE TRIGGER IF NOT EXISTS protect_primary_move_foreign_path BEFORE UPDATE OF path, source_id ON project_workspaces
              WHEN (NEW.path IS NOT OLD.path OR NEW.source_id IS NOT OLD.source_id) AND EXISTS
                (SELECT 1 FROM workspace_moves WHERE primary_snapshot IS NOT NULL AND source_id = NEW.source_id
                  AND (((CASE WHEN substr(NEW.path,1,1)='/' THEN rtrim(NEW.path,'/') ELSE lower(rtrim(replace(NEW.path,'/',char(92)),char(92))) END) = (CASE WHEN substr(workspace_path,1,1)='/' THEN rtrim(workspace_path,'/') ELSE lower(rtrim(replace(workspace_path,'/',char(92)),char(92))) END) OR instr((CASE WHEN substr(NEW.path,1,1)='/' THEN rtrim(NEW.path,'/') ELSE lower(rtrim(replace(NEW.path,'/',char(92)),char(92))) END), (CASE WHEN substr(workspace_path,1,1)='/' THEN rtrim(workspace_path,'/') ELSE lower(rtrim(replace(workspace_path,'/',char(92)),char(92))) END) || (CASE WHEN substr(workspace_path,1,1)='/' THEN '/' ELSE char(92) END)) = 1
            OR instr((CASE WHEN substr(workspace_path,1,1)='/' THEN rtrim(workspace_path,'/') ELSE lower(rtrim(replace(workspace_path,'/',char(92)),char(92))) END), (CASE WHEN substr(NEW.path,1,1)='/' THEN rtrim(NEW.path,'/') ELSE lower(rtrim(replace(NEW.path,'/',char(92)),char(92))) END) || (CASE WHEN substr(workspace_path,1,1)='/' THEN '/' ELSE char(92) END)) = 1) OR ((CASE WHEN substr(NEW.path,1,1)='/' THEN rtrim(NEW.path,'/') ELSE lower(rtrim(replace(NEW.path,'/',char(92)),char(92))) END) = (CASE WHEN substr(destination_path,1,1)='/' THEN rtrim(destination_path,'/') ELSE lower(rtrim(replace(destination_path,'/',char(92)),char(92))) END) OR instr((CASE WHEN substr(NEW.path,1,1)='/' THEN rtrim(NEW.path,'/') ELSE lower(rtrim(replace(NEW.path,'/',char(92)),char(92))) END), (CASE WHEN substr(destination_path,1,1)='/' THEN rtrim(destination_path,'/') ELSE lower(rtrim(replace(destination_path,'/',char(92)),char(92))) END) || (CASE WHEN substr(destination_path,1,1)='/' THEN '/' ELSE char(92) END)) = 1
            OR instr((CASE WHEN substr(destination_path,1,1)='/' THEN rtrim(destination_path,'/') ELSE lower(rtrim(replace(destination_path,'/',char(92)),char(92))) END), (CASE WHEN substr(NEW.path,1,1)='/' THEN rtrim(NEW.path,'/') ELSE lower(rtrim(replace(NEW.path,'/',char(92)),char(92))) END) || (CASE WHEN substr(destination_path,1,1)='/' THEN '/' ELSE char(92) END)) = 1)))
              BEGIN SELECT RAISE(ABORT, 'Project path has a pending primary move.'); END;
              CREATE TRIGGER IF NOT EXISTS protect_primary_move_delete BEFORE DELETE ON project_workspaces
              WHEN EXISTS (SELECT 1 FROM workspace_moves WHERE primary_snapshot IS NOT NULL AND project_id = OLD.project_id)
              BEGIN SELECT RAISE(ABORT, 'Project has a pending primary move.'); END;
              CREATE TRIGGER IF NOT EXISTS protect_primary_move_operation BEFORE INSERT ON workspace_moves
              WHEN EXISTS (SELECT 1 FROM workspace_moves WHERE project_id = NEW.project_id
                AND (NEW.primary_snapshot IS NOT NULL OR primary_snapshot IS NOT NULL))
              BEGIN SELECT RAISE(ABORT, 'Project has a pending move.'); END;
        "#)
}

/// Preserves existing commands as ungrouped non-favorites while adding project-local organization.
fn organize_project_commands(database: &Connection) -> rusqlite::Result<()> {
    if !table_exists(database, "project_commands")? {
        return Ok(());
    }
    add_column_if_missing(
        database,
        "project_commands",
        "group_name",
        "TEXT CHECK(group_name IS NULL OR length(group_name) <= 100)",
    )?;
    add_column_if_missing(
        database,
        "project_commands",
        "is_favorite",
        "INTEGER NOT NULL DEFAULT 0 CHECK(is_favorite IN (0,1))",
    )
}

/// Allows explicit movement of imported secondaries without changing ownership or other lifecycle guards.
fn allow_imported_workspace_moves(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(r#"
            DROP TRIGGER protect_move_identity;
            CREATE TRIGGER protect_move_identity BEFORE INSERT ON workspace_moves
            WHEN NOT EXISTS (SELECT 1 FROM project_workspaces w JOIN project_workspaces p ON p.id = NEW.primary_workspace_id
              WHERE w.id = NEW.workspace_id AND w.project_id = NEW.project_id AND w.source_id = NEW.source_id
                AND w.path = NEW.workspace_path AND w.removed_at IS NULL
                AND ((NEW.primary_snapshot IS NULL AND w.is_primary = 0)
                  OR (NEW.primary_snapshot IS NOT NULL AND w.is_primary = 1 AND w.id = p.id))
                AND p.project_id = NEW.project_id AND p.source_id = NEW.source_id AND p.path = NEW.project_path
                AND p.is_primary = 1 AND p.removed_at IS NULL)
              OR EXISTS (SELECT 1 FROM workspace_execution_reservations r JOIN project_workspaces w ON w.id = r.workspace_id
                WHERE w.id = NEW.workspace_id OR (NEW.primary_snapshot IS NOT NULL AND w.project_id = NEW.project_id))
              OR EXISTS (SELECT 1 FROM workspace_transitions t JOIN project_workspaces w
                ON w.id IN (t.from_workspace_id, t.to_workspace_id)
                WHERE w.id = NEW.workspace_id OR (NEW.primary_snapshot IS NOT NULL AND w.project_id = NEW.project_id))
              OR EXISTS (SELECT 1 FROM project_workspaces WHERE source_id = NEW.source_id AND removed_at IS NULL
                AND (CASE WHEN substr(path,1,1)='/' THEN path ELSE lower(replace(path,'/',char(92))) END)
                  = (CASE WHEN substr(NEW.destination_path,1,1)='/' THEN NEW.destination_path ELSE lower(replace(NEW.destination_path,'/',char(92))) END))
            BEGIN SELECT RAISE(ABORT, 'Move identity is unavailable, occupied or reserved.'); END;
        "#)
}

/// Adds opt-in observation baselines without inventing activity for existing workspaces.
fn record_workspace_changes(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS workspace_change_observations (
              workspace_id TEXT PRIMARY KEY REFERENCES project_workspaces(id) ON DELETE CASCADE,
              project_id TEXT NOT NULL, source_id TEXT NOT NULL, workspace_path TEXT NOT NULL,
              fingerprint TEXT NOT NULL CHECK(length(fingerprint) = 64),
              checked_at TEXT NOT NULL, last_changed_at TEXT,
              has_changes INTEGER NOT NULL CHECK(has_changes IN (0, 1))
            )
        "#,
    )
}

/// Preserves existing memberships while allowing persistent empty groups and legacy command writes.
fn register_command_groups(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS project_command_groups (
              project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
              name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 100),
              sort_order INTEGER NOT NULL,
              PRIMARY KEY(project_id, name)
            );
        "#,
    )?;
    if !table_exists(database, "project_commands")? {
        return Ok(());
    }
    database.execute_batch(r#"
            INSERT OR IGNORE INTO project_command_groups (project_id, name, sort_order)
              SELECT project_id, group_name, MIN(sort_order) FROM project_commands
              WHERE group_name IS NOT NULL GROUP BY project_id, group_name;
            CREATE TRIGGER IF NOT EXISTS register_command_group_insert AFTER INSERT ON project_commands
            WHEN NEW.group_name IS NOT NULL
            BEGIN
              INSERT OR IGNORE INTO project_command_groups (project_id, name, sort_order)
              VALUES (NEW.project_id, NEW.group_name,
                (SELECT COALESCE(MAX(sort_order), -1) + 1 FROM project_command_groups WHERE project_id = NEW.project_id));
            END;
            CREATE TRIGGER IF NOT EXISTS register_command_group_update AFTER UPDATE OF group_name ON project_commands
            WHEN NEW.group_name IS NOT NULL
            BEGIN
              INSERT OR IGNORE INTO project_command_groups (project_id, name, sort_order)
              VALUES (NEW.project_id, NEW.group_name,
                (SELECT COALESCE(MAX(sort_order), -1) + 1 FROM project_command_groups WHERE project_id = NEW.project_id));
            END;
        "#)
}
