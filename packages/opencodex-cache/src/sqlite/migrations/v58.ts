import type { Database } from "better-sqlite3";

/** Preserves Rust chat send outcomes across application and backend restarts. */
export function applySchemaMigrationV58(database: Database): void {
  database.transaction(() => {
    if (database.prepare("SELECT version FROM schema_migrations WHERE version = 58").get() !== undefined) return;
    database.exec(`
      CREATE TABLE IF NOT EXISTS chat_send_receipts (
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
      );
    `);
    database.prepare("INSERT INTO schema_migrations VALUES (58, ?)").run(new Date().toISOString());
  }).immediate();
}
