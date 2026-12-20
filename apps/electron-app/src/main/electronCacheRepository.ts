import fs from "node:fs";
import path from "node:path";

import Database from "better-sqlite3";
import {
  createOpenCodexSqliteCacheRepository,
  type OpenCodexCacheRepository
} from "@open-codex-ui/opencodex-cache";

/**
 * Opens the optional cache in Electron's user data directory after legacy migration.
 * Returns null and logs the failure if migration or SQLite initialization fails.
 */
export async function createCacheRepository(
  userDataPath: string
): Promise<OpenCodexCacheRepository | null> {
  try {
    const cacheDirectory = path.join(userDataPath, "opencodex-cache");
    await migrateLegacyCacheDirectory(userDataPath, cacheDirectory);

    return createOpenCodexSqliteCacheRepository({
      directory: cacheDirectory
    });
  } catch (error) {
    console.log(`[OpenCodexUI] SQLite cache unavailable: ${String(error)}`);
    return null;
  }
}

/**
 * Snapshots the legacy database, including committed WAL pages, before publishing it.
 * Both backends keep the source and accept an already published destination.
 */
export async function migrateLegacyCacheDirectory(
  userDataPath: string, cacheDirectory: string
): Promise<void> {
  const databaseFileName = "opencodex-cache.sqlite";
  const legacyDirectory = path.join(userDataPath, "cache");
  const legacyDatabasePath = path.join(legacyDirectory, databaseFileName);
  const targetDatabasePath = path.join(cacheDirectory, databaseFileName);

  if (!fs.existsSync(legacyDatabasePath) || fs.existsSync(targetDatabasePath)) {
    return;
  }

  requireNoOrphanSidecars(targetDatabasePath);
  fs.mkdirSync(cacheDirectory, { recursive: true });
  const stageDirectory = fs.mkdtempSync(path.join(cacheDirectory, ".legacy-cache-"));
  const stage = path.join(stageDirectory, databaseFileName);
  try {
    const source = new Database(legacyDatabasePath, { readonly: true, fileMustExist: true });
    try {
      await source.backup(stage);
    } finally {
      source.close();
    }
    requireNoOrphanSidecars(targetDatabasePath);
    try {
      fs.linkSync(stage, targetDatabasePath);
    } catch (error) {
      if (!(error instanceof Error && "code" in error && error.code === "EEXIST")) throw error;
    }
  } finally {
    fs.rmSync(stageDirectory, { recursive: true, force: true });
  }
}

/** Refuses to associate a new main database with remnants of an unrelated database. */
function requireNoOrphanSidecars(databasePath: string): void {
  const hasSidecar = ["-wal", "-shm", "-journal"].some(suffix => fs.existsSync(databasePath + suffix));
  if (hasSidecar && !fs.existsSync(databasePath)) {
    throw new Error("The cache destination has SQLite sidecars without a database.");
  }
}
