import type { Database } from "better-sqlite3";

/** Makes the discussion creation reservation exclusive across application processes. */
export function applySchemaMigrationV57(database: Database): void {
  database.transaction(() => {
    if (database.prepare("SELECT version FROM schema_migrations WHERE version = 57").get() !== undefined) return;
    database.exec(`
      CREATE TRIGGER IF NOT EXISTS protect_discussion_creation
      BEFORE INSERT ON workspace_execution_reservations
      WHEN NEW.thread_id IS NULL AND EXISTS (
        SELECT 1 FROM projects p WHERE p.id = NEW.project_id AND p.kind = 'discussion'
        AND (p.discussion_creation_cancelled = 1 OR p.discussion_thread_id IS NOT NULL
          OR EXISTS (SELECT 1 FROM workspace_execution_reservations r WHERE r.project_id = p.id))
      ) BEGIN SELECT RAISE(ABORT, 'Discussion creation is already reserved, confirmed, or cancelled.'); END;
    `);
    database.prepare("INSERT INTO schema_migrations VALUES (57, ?)").run(new Date().toISOString());
  }).immediate();
}
