import { createRequire } from "node:module";
import path from "node:path";
import { DaemonDesktopBackend } from "./DaemonDesktopBackend.js";
import type { DesktopBackend, DesktopBackendOptions } from "./DesktopBackend.js";

/** Opens the regular daemon backend or the explicitly selected comparison runtime. */
export async function openDesktopBackend(
  mode: "daemon" | "legacy", daemonPath: string, options: DesktopBackendOptions
): Promise<DesktopBackend> {
  const workerPath = path.join(__dirname, "backend.cjs");
  if (mode === "legacy") {
    const load = createRequire(__filename);
    const worker = load(workerPath) as typeof import("./worker.js");
    return await worker.openLegacyDesktopBackend(options);
  }
  return await DaemonDesktopBackend.start(daemonPath, workerPath, options);
}
