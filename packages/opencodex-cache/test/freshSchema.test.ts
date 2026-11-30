import { readFileSync } from "node:fs";
import Database from "better-sqlite3";
import { expect, it } from "vitest";
import { runMigrations } from "../src/sqlite/migrations/index.js";

/** Reads the schema, migration history, and profile-independent source defaults. */
function inspect(database: Database.Database): unknown {
  return {
    schema: database.prepare(
      "SELECT name, type, tbl_name, sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name"
    ).all(),
    versions: database.prepare("SELECT version FROM schema_migrations ORDER BY version").all(),
    sources: database.prepare("SELECT kind, name, settings FROM sources").all(),
    orphanedReferences: database.pragma("foreign_key_check")
  };
}

it("test_cache_schema_should_match_legacy_migrations_when_creating_a_fresh_profile", () => {
  const legacy = new Database(":memory:");
  const native = new Database(":memory:");
  try {
    legacy.pragma("foreign_keys = ON");
    native.pragma("foreign_keys = ON");
    runMigrations(legacy);
    const snapshot = readFileSync(new URL("../schema/current.sql", import.meta.url), "utf8").replaceAll("\r\n", "\n");
    native.exec(snapshot.replace("__OPENCODEX_DEFAULT_SOURCE_ID__", "fixture-source"));

    expect(inspect(native)).toEqual(inspect(legacy));
    runMigrations(native);
    expect(inspect(native)).toEqual(inspect(legacy));
  } finally {
    native.close();
    legacy.close();
  }
});
