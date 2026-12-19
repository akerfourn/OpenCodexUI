import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import Database from "better-sqlite3";

import {
  createOpenCodexSqliteCacheRepository,
  type OpenCodexCacheRepository
} from "@open-codex-ui/opencodex-cache";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  createCacheRepository,
  migrateLegacyCacheDirectory
} from "../src/main/electronCacheRepository.js";

describe("Electron cache initialization", () => {
  let userDataPath: string;
  let legacyDirectory: string;
  let cacheDirectory: string;
  let legacyDatabasePath: string;
  let targetDatabasePath: string;
  let repository: OpenCodexCacheRepository | null;

  beforeEach(() => {
    userDataPath = fs.mkdtempSync(path.join(os.tmpdir(), "opencodexui-cache-"));
    legacyDirectory = path.join(userDataPath, "cache");
    cacheDirectory = path.join(userDataPath, "opencodex-cache");
    legacyDatabasePath = path.join(legacyDirectory, "opencodex-cache.sqlite");
    targetDatabasePath = path.join(cacheDirectory, "opencodex-cache.sqlite");
    repository = null;
  });

  afterEach(async () => {
    await repository?.close();
    vi.restoreAllMocks();
    fs.rmSync(userDataPath, { recursive: true, force: true });
  });

  it("should import committed WAL rows while keeping the legacy database and Chromium files", async () => {
    fs.mkdirSync(legacyDirectory);
    const chromiumCachePath = path.join(legacyDirectory, "chromium-entry");
    fs.writeFileSync(chromiumCachePath, "Chromium contents");
    const source = new Database(legacyDatabasePath);
    try {
      source.pragma("journal_mode = WAL");
      source.pragma("wal_autocheckpoint = 0");
      source.exec("CREATE TABLE sample (body TEXT NOT NULL)");
      source.pragma("wal_checkpoint(TRUNCATE)");
      source.prepare("INSERT INTO sample (body) VALUES (?)").run("WAL entry");
      expect(fs.statSync(`${legacyDatabasePath}-wal`).size).toBeGreaterThan(0);

      await Promise.all([
        migrateLegacyCacheDirectory(userDataPath, cacheDirectory),
        migrateLegacyCacheDirectory(userDataPath, cacheDirectory)
      ]);
      expect(readSample(targetDatabasePath)).toEqual({ body: "WAL entry" });
      expect(fs.existsSync(legacyDatabasePath)).toBe(true);
      expect(fs.statSync(`${legacyDatabasePath}-wal`).size).toBeGreaterThan(0);
    } finally {
      source.close();
    }
    expect(fs.readFileSync(chromiumCachePath, "utf8")).toBe("Chromium contents");
  });

  it("should leave both databases and their sidecars untouched when the target database exists", async () => {
    fs.mkdirSync(legacyDirectory);
    fs.mkdirSync(cacheDirectory);
    for (const suffix of ["", "-wal", "-shm"]) {
      fs.writeFileSync(`${legacyDatabasePath}${suffix}`, `legacy${suffix}`);
      fs.writeFileSync(`${targetDatabasePath}${suffix}`, `target${suffix}`);
    }

    await migrateLegacyCacheDirectory(userDataPath, cacheDirectory);

    for (const suffix of ["", "-wal", "-shm"]) {
      expect(fs.readFileSync(`${legacyDatabasePath}${suffix}`, "utf8")).toBe(`legacy${suffix}`);
      expect(fs.readFileSync(`${targetDatabasePath}${suffix}`, "utf8")).toBe(`target${suffix}`);
    }
  });

  it("should ignore orphan sidecars when no legacy database exists", async () => {
    fs.mkdirSync(legacyDirectory);
    fs.writeFileSync(`${legacyDatabasePath}-wal`, "orphan writes");

    await migrateLegacyCacheDirectory(userDataPath, cacheDirectory);

    expect(fs.existsSync(cacheDirectory)).toBe(false);
    expect(fs.readFileSync(`${legacyDatabasePath}-wal`, "utf8")).toBe("orphan writes");
  });

  it("should tolerate missing sidecars and repeated migrations", async () => {
    fs.mkdirSync(legacyDirectory);
    const source = new Database(legacyDatabasePath);
    try {
      source.exec("CREATE TABLE sample (body TEXT NOT NULL)");
      source.prepare("INSERT INTO sample (body) VALUES (?)").run("Database entry");
    } finally {
      source.close();
    }

    await migrateLegacyCacheDirectory(userDataPath, cacheDirectory);
    await migrateLegacyCacheDirectory(userDataPath, cacheDirectory);
    expect(readSample(targetDatabasePath)).toEqual({ body: "Database entry" });
    expect(fs.existsSync(`${targetDatabasePath}-wal`)).toBe(false);
    expect(fs.existsSync(`${targetDatabasePath}-shm`)).toBe(false);
  });

  it("should refuse to attach orphaned target sidecars to an imported database", async () => {
    fs.mkdirSync(legacyDirectory);
    fs.mkdirSync(cacheDirectory);
    fs.writeFileSync(legacyDatabasePath, "database contents");
    for (const suffix of ["-wal", "-shm"]) {
      fs.writeFileSync(`${legacyDatabasePath}${suffix}`, `legacy${suffix}`);
      fs.writeFileSync(`${targetDatabasePath}${suffix}`, `target${suffix}`);
    }

    await expect(migrateLegacyCacheDirectory(userDataPath, cacheDirectory))
      .rejects.toThrow("sidecars without a database");
    expect(fs.existsSync(targetDatabasePath)).toBe(false);
    for (const suffix of ["-wal", "-shm"]) {
      expect(fs.readFileSync(`${legacyDatabasePath}${suffix}`, "utf8")).toBe(`legacy${suffix}`);
      expect(fs.readFileSync(`${targetDatabasePath}${suffix}`, "utf8")).toBe(`target${suffix}`);
    }
  });

  it("should initialize a usable SQLite cache on first launch", async () => {
    repository = await createCacheRepository(userDataPath);

    expect(repository).not.toBeNull();
    expect(fs.existsSync(targetDatabasePath)).toBe(true);
    expect(await repository?.listLogs({ limit: 10 })).toEqual({ logs: [], hasMore: false });
  });

  it("should reopen existing SQLite data after importing the legacy database", async () => {
    repository = createOpenCodexSqliteCacheRepository({ directory: legacyDirectory });
    const savedLog = await repository.createLog({ type: "info", message: "Preserved cache entry" });
    await repository.close();
    repository = null;

    repository = await createCacheRepository(userDataPath);

    expect(repository).not.toBeNull();
    expect(await repository?.listLogs({ limit: 10 })).toEqual({ logs: [savedLog], hasMore: false });
    expect(fs.existsSync(legacyDatabasePath)).toBe(true);
    expect(fs.existsSync(targetDatabasePath)).toBe(true);
  });

  it("should log migration failure and disable the optional cache without deleting legacy data", async () => {
    fs.mkdirSync(legacyDirectory);
    fs.writeFileSync(legacyDatabasePath, "preserved legacy contents");
    fs.writeFileSync(cacheDirectory, "blocking file");
    const log = vi.spyOn(console, "log").mockImplementation(() => {});

    repository = await createCacheRepository(userDataPath);

    expect(repository).toBeNull();
    expect(log).toHaveBeenCalledTimes(1);
    expect(log).toHaveBeenCalledWith(expect.stringContaining("[OpenCodexUI] SQLite cache unavailable:"));
    expect(fs.readFileSync(legacyDatabasePath, "utf8")).toBe("preserved legacy contents");
    expect(fs.readFileSync(cacheDirectory, "utf8")).toBe("blocking file");
  });

  it("should log SQLite initialization failure and disable the optional cache", async () => {
    fs.mkdirSync(cacheDirectory);
    fs.mkdirSync(targetDatabasePath);
    const log = vi.spyOn(console, "log").mockImplementation(() => {});

    repository = await createCacheRepository(userDataPath);

    expect(repository).toBeNull();
    expect(log).toHaveBeenCalledTimes(1);
    expect(log).toHaveBeenCalledWith(expect.stringContaining("[OpenCodexUI] SQLite cache unavailable:"));
    expect(fs.statSync(targetDatabasePath).isDirectory()).toBe(true);
  });
});

/** Reads the imported sample through SQLite instead of relying on its physical page layout. */
function readSample(databasePath: string): unknown {
  const database = new Database(databasePath, { readonly: true, fileMustExist: true });
  try {
    return database.prepare("SELECT body FROM sample").get();
  } finally {
    database.close();
  }
}
