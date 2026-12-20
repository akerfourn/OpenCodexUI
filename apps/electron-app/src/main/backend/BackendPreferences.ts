import { randomUUID } from "node:crypto";
import { mkdir, readFile, rename, rm, writeFile } from "node:fs/promises";
import path from "node:path";
import { isBackendMode } from "@open-codex-ui/opencodex-protocol";
import type { OpenCodexBackendMode, OpenCodexBackendPreferences } from "@open-codex-ui/opencodex-protocol";

/** Owns experimental backend selection independently of the running backend. */
export class BackendPreferences {
  /** Loads experimental preferences before the application starts a backend. */
  static async open(directory: string, override: unknown): Promise<BackendPreferences> {
    const environmentOverride = isBackendMode(override) ? override : null;
    if (override !== undefined && override !== "" && environmentOverride === null) {
      throw new Error("Unsupported OPENCODEX_BACKEND value. Use rust, legacy or daemon.");
    }
    const file = path.join(directory, "experimental.json");
    let data: unknown;
    try {
      data = JSON.parse(await readFile(file, "utf8")) as unknown;
    } catch (error) {
      if (!(error instanceof SyntaxError) && (error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
    }
    const backend = data !== null && typeof data === "object" && "backend" in data ? data.backend : undefined;
    return new BackendPreferences(file, isBackendMode(backend) ? backend : "legacy", environmentOverride);
  }

  /** Keeps the running mode fixed for the lifetime of the Electron process. */
  private constructor(
    private readonly file: string,
    private backend: OpenCodexBackendMode,
    private readonly environmentOverride: OpenCodexBackendMode | null
  ) {
    this.runningBackend = environmentOverride ?? backend;
  }

  /** Mode used for startup and for recovering a backend within the same process. */
  readonly runningBackend: OpenCodexBackendMode;

  /** Reports the selection and which backend is currently running. */
  get(): OpenCodexBackendPreferences {
    return { backend: this.backend, runningBackend: this.runningBackend, environmentOverride: this.environmentOverride };
  }

  /** Atomically saves only the selection for the next launch. */
  async set(backend: unknown): Promise<OpenCodexBackendPreferences> {
    if (!isBackendMode(backend)) throw new Error("Unsupported application backend.");
    await mkdir(path.dirname(this.file), { recursive: true });
    const temporary = `${this.file}.${randomUUID()}.tmp`;
    try {
      await writeFile(temporary, JSON.stringify({ backend }, null, 2) + "\n", { flag: "wx" });
      await rename(temporary, this.file);
      this.backend = backend;
    } finally {
      await rm(temporary, { force: true });
    }
    return this.get();
  }
}
