import { applySchemaMigrationV49 } from "./v49.js";
import { applySchemaMigrationV50 } from "./v50.js";
import { applySchemaMigrationV51 } from "./v51.js";
import { applySchemaMigrationV52 } from "./v52.js";
import { applySchemaMigrationV53 } from "./v53.js";
import { applySchemaMigrationV54 } from "./v54.js";
import { applySchemaMigrationV56 } from "./v56.js";
import { applySchemaMigrationV55 } from "./v55.js";
import { applySchemaMigrationV57 } from "./v57.js";
import { applySchemaMigrationV58 } from "./v58.js";
import { applySchemaMigrationV45 } from "./v45.js";
import { applySchemaMigrationV46 } from "./v46.js";
import { applySchemaMigrationV47 } from "./v47.js";
import { applySchemaMigrationV48 } from "./v48.js";
import { applySchemaMigrationV37 } from "./v37.js";
import { applySchemaMigrationV36 } from "./v36.js";
import { applySchemaMigrationV35 } from "./v35.js";
import { applySchemaMigrationV34 } from "./v34.js";
import type { Database as BetterSqliteDatabase } from "better-sqlite3";

import { applySchemaMigrationV1 } from "./v01.js";
import { applySchemaMigrationV2 } from "./v02.js";
import { applySchemaMigrationV3 } from "./v03.js";
import { applySchemaMigrationV4 } from "./v04.js";
import { applySchemaMigrationV5 } from "./v05.js";
import { applySchemaMigrationV6 } from "./v06.js";
import { applySchemaMigrationV7 } from "./v07.js";
import { applySchemaMigrationV8 } from "./v08.js";
import { applySchemaMigrationV9 } from "./v09.js";
import { applySchemaMigrationV10 } from "./v10.js";
import { applySchemaMigrationV11 } from "./v11.js";
import { applySchemaMigrationV12 } from "./v12.js";
import { applySchemaMigrationV13 } from "./v13.js";
import { applySchemaMigrationV14 } from "./v14.js";
import { applySchemaMigrationV15 } from "./v15.js";
import { applySchemaMigrationV16 } from "./v16.js";
import { applySchemaMigrationV17 } from "./v17.js";
import { applySchemaMigrationV18 } from "./v18.js";
import { applySchemaMigrationV19 } from "./v19.js";
import { applySchemaMigrationV20 } from "./v20.js";
import { applySchemaMigrationV21 } from "./v21.js";
import { applySchemaMigrationV22 } from "./v22.js";
import { applySchemaMigrationV23 } from "./v23.js";
import { applySchemaMigrationV24 } from "./v24.js";
import { applySchemaMigrationV25 } from "./v25.js";
import { applySchemaMigrationV26 } from "./v26.js";
import { applySchemaMigrationV27 } from "./v27.js";
import { applySchemaMigrationV28 } from "./v28.js";
import { applySchemaMigrationV31 } from "./v31.js";
import { applySchemaMigrationV30 } from "./v30.js";
import { applySchemaMigrationV29 } from "./v29.js";
import { applySchemaMigrationV32 } from "./v32.js";
import { applySchemaMigrationV33 } from "./v33.js";
import { applySchemaMigrationV38 } from "./v38.js";
import { applySchemaMigrationV40 } from "./v40.js";
import { applySchemaMigrationV42 } from "./v42.js";
import { applySchemaMigrationV44 } from "./v44.js";
import { applySchemaMigrationV43 } from "./v43.js";
import { applySchemaMigrationV41 } from "./v41.js";
import { applySchemaMigrationV39 } from "./v39.js";

const migrations = [
  applySchemaMigrationV1,
  applySchemaMigrationV2,
  applySchemaMigrationV3,
  applySchemaMigrationV4,
  applySchemaMigrationV5,
  applySchemaMigrationV6,
  applySchemaMigrationV7,
  applySchemaMigrationV8,
  applySchemaMigrationV9,
  applySchemaMigrationV10,
  applySchemaMigrationV11,
  applySchemaMigrationV12,
  applySchemaMigrationV13,
  applySchemaMigrationV14,
  applySchemaMigrationV15,
  applySchemaMigrationV16,
  applySchemaMigrationV17,
  applySchemaMigrationV18,
  applySchemaMigrationV19,
  applySchemaMigrationV20,
  applySchemaMigrationV21,
  applySchemaMigrationV22,
  applySchemaMigrationV23,
  applySchemaMigrationV24,
  applySchemaMigrationV25,
  applySchemaMigrationV26,
  applySchemaMigrationV27,
  applySchemaMigrationV28,
  applySchemaMigrationV29,
  applySchemaMigrationV30,
  applySchemaMigrationV31,
  applySchemaMigrationV32,
  applySchemaMigrationV33,
  applySchemaMigrationV34,
  applySchemaMigrationV35,
  applySchemaMigrationV36,
  applySchemaMigrationV37,
  applySchemaMigrationV38,
  applySchemaMigrationV39,
  applySchemaMigrationV40,
  applySchemaMigrationV41,
  applySchemaMigrationV42,
  applySchemaMigrationV43,
  applySchemaMigrationV44,
  applySchemaMigrationV45,
  applySchemaMigrationV46,
  applySchemaMigrationV47,
  applySchemaMigrationV48,
  applySchemaMigrationV49,
  applySchemaMigrationV50,
  applySchemaMigrationV51,
  applySchemaMigrationV52,
  applySchemaMigrationV53,
  applySchemaMigrationV54,
  applySchemaMigrationV55,
  applySchemaMigrationV56,
  applySchemaMigrationV57,
  applySchemaMigrationV58,
];

/**
 * Applies all database schema migrations required by the SQLite cache.
 *
 * @param database Open SQLite database connection.
 * @returns Nothing.
 */
export function runMigrations(database: BetterSqliteDatabase): void {
  database.exec(`
    CREATE TABLE IF NOT EXISTS schema_migrations (
      version INTEGER PRIMARY KEY,
      applied_at TEXT NOT NULL
    );
  `);

  const recorded = database.prepare("SELECT version FROM schema_migrations").pluck().all() as number[];
  const applied = new Set(recorded);
  for (const [index, migrate] of migrations.entries()) {
    const version = index + 1;
    if (applied.has(version)) continue;
    applyPendingMigration(database, version, migrate);
  }
}

/** Rechecks each pending migration after acquiring the same writer lock as the Rust daemon. */
function applyPendingMigration(
  database: BetterSqliteDatabase,
  version: number,
  migrate: (database: BetterSqliteDatabase) => void
): void {
  // These historical steps rebuild referenced tables. SQLite ignores this pragma inside a transaction.
  const rebuild = version === 4 || version === 5 || version === 16;
  if (rebuild) database.pragma("foreign_keys = OFF");
  try {
    database.transaction(() => migrate(database)).immediate();
  } finally {
    if (rebuild) database.pragma("foreign_keys = ON");
  }
}
