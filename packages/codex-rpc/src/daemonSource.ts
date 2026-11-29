import { isRecord } from "./events";
import type { CodexNotification } from "./types";

const sourceMethods = new Set([
  "fs/readFile", "fs/writeFile", "fs/readDirectory", "fs/getMetadata", "fs/createDirectory",
  "process/spawn", "process/writeStdin", "process/kill", "command/exec",
  "config/read", "config/batchWrite", "configRequirements/read",
  "fuzzyFileSearch", "skills/list", "app/list", "mcpServerStatus/list",
  "account/read", "account/rateLimits/read", "account/rateLimitResetCredit/consume",
  "plugin/list", "plugin/installed", "plugin/search", "plugin/read", "plugin/install", "plugin/uninstall"
]);

const eventMethods = new Map([
  ["process.output", "process/outputDelta"], ["process.exited", "process/exited"],
  ["command.output", "command/exec/outputDelta"], ["account.rateLimitsUpdated", "account/rateLimits/updated"],
  ["realtime.started", "thread/realtime/started"], ["realtime.closed", "thread/realtime/closed"],
  ["realtime.error", "thread/realtime/error"], ["realtime.transcriptDelta", "thread/realtime/transcript/delta"],
  ["realtime.transcriptDone", "thread/realtime/transcript/done"]
]);

/** Adapts the provider-facing client methods to the daemon source contract. */
export function daemonSourceCall(method: string, params: unknown): { method: string; params: unknown } {
  if (!sourceMethods.has(method)) return { method, params };
  const daemonMethod = `opencodex/${method}`;
  if (!isRecord(params)) return { method: daemonMethod, params };
  const { cwd, ...options } = params;
  if (cwd !== undefined) options.workingDirectory = cwd;
  if (method === "process/spawn" || method === "command/exec") {
    const { command, ...process } = options;
    return { method: daemonMethod, params: { ...process, argv: command } };
  }
  return { method: daemonMethod, params: options };
}

/** Delivers daemon process and source events through the existing subscribers. */
export function readDaemonSourceEvent(notification: CodexNotification): CodexNotification {
  if (notification.method !== "opencodex/source/event" || !isRecord(notification.params)) return notification;
  const { kind, payload } = notification.params;
  const method = typeof kind === "string" ? eventMethods.get(kind) : undefined;
  if (method === undefined) return notification;
  return { method, params: payload };
}
