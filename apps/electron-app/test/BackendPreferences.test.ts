import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { expect, it } from "vitest";
import { BackendPreferences } from "../src/main/backend/BackendPreferences.js";

it("starts with Node.js and applies the saved Rust opt-in after restart", async () => {
  const directory = await mkdtemp(path.join(tmpdir(), "opencodex-backend-"));
  try {
    const preferences = await BackendPreferences.open(directory, undefined);
    expect(preferences.get()).toEqual({ backend: "legacy", runningBackend: "legacy", environmentOverride: null });
    await expect(preferences.set("rust")).resolves.toMatchObject({ backend: "rust", runningBackend: "legacy" });
    expect((await BackendPreferences.open(directory, undefined)).runningBackend).toBe("rust");
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

it("gives the environment override priority and still saves the user's choice", async () => {
  const directory = await mkdtemp(path.join(tmpdir(), "opencodex-backend-"));
  try {
    const overridden = await BackendPreferences.open(directory, "daemon");
    expect(overridden.get()).toEqual({ backend: "legacy", runningBackend: "daemon", environmentOverride: "daemon" });
    await expect(overridden.set("rust")).resolves.toMatchObject({ backend: "rust", runningBackend: "daemon" });
    await expect(overridden.set("unknown")).rejects.toThrow("Unsupported application backend");
    const stableOverride = await BackendPreferences.open(directory, "legacy");
    expect(stableOverride.get()).toEqual({ backend: "rust", runningBackend: "legacy", environmentOverride: "legacy" });
    expect((await BackendPreferences.open(directory, "")).runningBackend).toBe("rust");
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

it("rejects an invalid explicit backend selection at startup", async () => {
  const directory = await mkdtemp(path.join(tmpdir(), "opencodex-backend-"));
  try {
    await expect(BackendPreferences.open(directory, "rustt")).rejects.toThrow("Unsupported OPENCODEX_BACKEND");
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

it("falls back to Node.js when a saved choice is invalid", async () => {
  const directory = await mkdtemp(path.join(tmpdir(), "opencodex-backend-"));
  try {
    await writeFile(path.join(directory, "experimental.json"), '{"backend":"unknown"}');
    expect((await BackendPreferences.open(directory, undefined)).get()).toEqual({
      backend: "legacy", runningBackend: "legacy", environmentOverride: null
    });
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});
