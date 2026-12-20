import { isRecord } from "./events";
import type { CodexNotification, CodexServerRequest } from "./types";
import { daemonSourceCall, readDaemonSourceEvent } from "./daemonSource";

const chatMethods = new Set([
  "thread/start", "thread/resume", "thread/read", "thread/loaded/list", "thread/turns/list", "thread/items/list",
  "thread/fork", "thread/revert", "thread/rollback", "thread/unsubscribe", "thread/archive",
  "thread/unarchive", "thread/delete", "thread/compact/start", "thread/name/set",
  "thread/goal/get", "thread/goal/set", "thread/goal/clear", "turn/start", "turn/steer", "turn/interrupt", "review/start",
  "thread/settings/update", "thread/backgroundTerminals/list", "thread/realtime/start", "thread/realtime/appendAudio"
]);

const eventMethods = new Map([
  ["thread.started", "thread/started"], ["thread.closed", "thread/closed"],
  ["thread.statusChanged", "thread/status/changed"], ["thread.tokenUsageUpdated", "thread/tokenUsage/updated"],
  ["thread.goalUpdated", "thread/goal/updated"], ["thread.goalCleared", "thread/goal/cleared"],
  ["turn.started", "turn/started"], ["turn.completed", "turn/completed"],
  ["turn.planUpdated", "turn/plan/updated"], ["turn.diffUpdated", "turn/diff/updated"],
  ["item.started", "item/started"], ["item.completed", "item/completed"],
  ["text.delta", "item/agentMessage/delta"], ["reasoning.delta", "item/reasoning/textDelta"],
  ["reasoning.summaryDelta", "item/reasoning/summaryTextDelta"],
  ["reasoning.summaryPartAdded", "item/reasoning/summaryPartAdded"], ["plan.delta", "item/plan/delta"],
  ["command.outputDelta", "item/commandExecution/outputDelta"], ["fileChange.outputDelta", "item/fileChange/outputDelta"],
  ["tool.progress", "item/mcpToolCall/progress"], ["rawResponseItem.completed", "rawResponseItem/completed"]
]);

const approvalMethods = new Map([
  ["command", "item/commandExecution/requestApproval"], ["fileChange", "item/fileChange/requestApproval"],
  ["legacyCommand", "execCommandApproval"], ["legacyFileChange", "applyPatchApproval"],
  ["permissions", "item/permissions/requestApproval"]
]);

/** Selects a daemon operation and maps input names without changing source paths or execution policy. */
export function daemonChatCall(method: string, params: unknown): { method: string; params: unknown } {
  if (!chatMethods.has(method)) return daemonSourceCall(method, params);
  const daemonMethod = `opencodex/${method}`;
  if (!isRecord(params)) return { method: daemonMethod, params };

  const { cwd, ...options } = params;
  if (cwd !== undefined) options.workingDirectory = cwd;
  if ((method === "turn/start" || method === "turn/steer") && Array.isArray(options.input)) {
    options.input = options.input.map(daemonInput);
  }
  return { method: daemonMethod, params: options };
}

/** Maps prepared text and image items to the names used by the daemon contract. */
function daemonInput(item: unknown): unknown {
  if (!isRecord(item)) return item;
  if (item.type === "localImage") return { ...item, type: "imageFile" };
  if (item.type === "text") {
    const { text_elements, ...text } = item;
    return { ...text, textElements: text_elements };
  }
  return item;
}

/** Feeds daemon chat events through the existing UI, cache and activity pipeline. */
export function readDaemonChatEvent(notification: CodexNotification): CodexNotification {
  if (notification.method !== "opencodex/chat/event") return readDaemonSourceEvent(notification);
  if (!isRecord(notification.params)) return notification;
  const { kind, payload } = notification.params;
  const method = typeof kind === "string" ? eventMethods.get(kind) : undefined;
  if (method === undefined) return notification;
  return { method, params: payload };
}

/** Restores presentation metadata while marking decisions owned by the daemon. */
export function readDaemonApproval(request: CodexServerRequest): CodexServerRequest {
  if (request.method !== "opencodex/approvals/requested" || !isRecord(request.params)) return request;
  const { kind, details } = request.params;
  const method = typeof kind === "string" ? approvalMethods.get(kind) : undefined;
  if (method === undefined) return request;
  return { id: request.id, method, params: details, daemonApproval: true };
}
