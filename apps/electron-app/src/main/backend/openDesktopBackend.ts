import { createRequire } from "node:module";
import path from "node:path";
import type { OpenCodexBackendMode } from "@open-codex-ui/opencodex-protocol";
import { DaemonDesktopBackend } from "./DaemonDesktopBackend.js";
import type { DesktopBackend, DesktopBackendOptions } from "./DesktopBackend.js";

/** Opens the selected Node.js, Rust or compatibility backend. */
export async function openDesktopBackend(
  mode: OpenCodexBackendMode, daemonPath: string, options: DesktopBackendOptions
): Promise<DesktopBackend> {
  if (mode === "rust") {
    return await DaemonDesktopBackend.start(daemonPath, {
      ...options, open: { ...options.open, nativeStartup: true }
    });
  }
  const workerPath = path.join(__dirname, "backend.cjs");
  if (mode === "legacy") {
    const load = createRequire(__filename);
    const worker = load(workerPath) as typeof import("./worker.js");
    return await worker.openLegacyDesktopBackend(options);
  }
  if (mode === "daemon") {
    return await DaemonDesktopBackend.start(daemonPath, options, workerPath);
  }
  throw new Error("Unsupported application backend.");
}
