import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { expect, it } from "vitest";
import { BackendPreferences } from "../src/main/backend/BackendPreferences.js";

it("keeps the active backend fixed and gives the environment priority on restart", async () => {
  const directory = await mkdtemp(path.join(tmpdir(), "opencodex-backend-"));
  try {
    const preferences = await BackendPreferences.open(directory, undefined);
    expect(preferences.runningBackend).toBe("rust");
    await expect(preferences.set("legacy")).resolves.toMatchObject({ backend: "legacy", runningBackend: "rust" });
    const overridden = await BackendPreferences.open(directory, "daemon");
    expect(overridden.get()).toEqual({ backend: "legacy", runningBackend: "daemon", environmentOverride: "daemon" });
    await expect(overridden.set("rust")).resolves.toMatchObject({ backend: "rust", runningBackend: "daemon" });
    await expect(overridden.set("unknown")).rejects.toThrow("Unsupported application backend");
    expect((await BackendPreferences.open(directory, "unknown")).runningBackend).toBe("rust");
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

it("defaults to standalone Rust when a saved backend is invalid", async () => {
  const directory = await mkdtemp(path.join(tmpdir(), "opencodex-backend-"));
  try {
    await writeFile(path.join(directory, "experimental.json"), '{"backend":"unknown"}');
    expect((await BackendPreferences.open(directory, undefined)).get()).toEqual({
      backend: "rust", runningBackend: "rust", environmentOverride: null
    });
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});
