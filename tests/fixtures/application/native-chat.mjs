import { createInterface } from "node:readline";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const transcript = process.argv[2] === "app-server" ? undefined : process.argv[2];
const threads = new Map(transcript && existsSync(transcript) ? JSON.parse(readFileSync(transcript)) : []);
const pending = new Map();
const loaded = new Set();
let nextThread = threads.size;
let nextTurn = [...threads.values()].reduce((count, thread) => count + thread.turns.length, 0);

/** Emits the small subset of external Codex frames used by application tests. */
function send(fields) {
  process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...fields }) + "\n");
}

/** Completes a turn before the original reply to exercise durable early-event correlation. */
function complete(frame, result) {
  const { thread, turn } = result;
  pending.delete(frame.id);
  thread.status = { type: "idle" };
  turn.status = "completed";
  thread.turns.push(turn);
  if (transcript) writeFileSync(transcript, JSON.stringify([...threads]));
  send({ method: "turn/completed", params: { threadId: thread.id, turn } });
  send({ id: result.requestId, result: { turn } });
}

createInterface({ input: process.stdin }).on("line", (line) => {
  const frame = JSON.parse(line);
  const params = frame.params ?? {};
  const reply = (result) => send({ id: frame.id, result });
  switch (frame.method) {
    case "initialize": return reply({ codexHome: "/synthetic" });
    case "initialized": return;
    case "model/list": return reply({ data: [{ id: "fixture", model: "fixture", displayName: "Fixture" }] });
    case "account/rateLimits/read": return reply({ rateLimits: { limitId: "codex", primary: { usedPercent: 5, windowDurationMins: 300 } } });
    case "thread/list": return reply({ data: params.archived ? [] : [...threads.values()] });
    case "thread/loaded/list": return reply({ data: [...loaded], nextCursor: null });
    case "thread/backgroundTerminals/list": return reply({ data: [], nextCursor: null });
    case "thread/unsubscribe": {
      loaded.delete(params.threadId);
      return reply({ status: "unsubscribed" });
    }
    case "config/read": {
      const file = join(params.cwd, ".codex", "config.toml");
      const data = existsSync(file) ? readFileSync(file, "utf8") : "";
      const id = /^default_permissions = "([^"]+)"/m.exec(data)?.[1];
      const network = /^enabled = (true|false)$/m.exec(data)?.[1];
      const root = /^("(?:[^"\\]|\\.)+") = true$/m.exec(data)?.[1];
      const permissions = id ? { [id]: {
        description: "OpenCodexUI project context.", extends: ":workspace",
        workspace_roots: { [root ? JSON.parse(root) : params.cwd]: true }, filesystem: { ":tmpdir": "read", ":slash_tmp": "read" },
        network: { enabled: network === "true" }
      } } : {};
      return reply({ config: { default_permissions: id ?? null, permissions,
        projects: { [params.cwd]: { trust_level: "trusted" } } } });
    }
    case "thread/start": {
      const thread = { id: `thread-${++nextThread}`, cwd: params.cwd, name: "Fixture conversation",
        status: { type: "idle" }, canAcceptDirectInput: true, turns: [] };
      threads.set(thread.id, thread);
      loaded.add(thread.id);
      return reply({ thread, model: "fixture", reasoningEffort: "medium", ...effectivePolicy(params) });
    }
    case "thread/read":
    case "thread/resume": {
      const thread = threads.get(params.threadId);
      if (thread === undefined) {
        return send({ id: frame.id, error: { code: -32602, message: "Thread not found." } });
      }
      if (frame.method === "thread/resume") {
        loaded.add(thread.id);
        if (params.permissions && params.cwd) thread.cwd = params.cwd;
      }
      return reply({ thread, cwd: thread.cwd, ...effectivePolicy(params) });
    }
    case "thread/goal/get": return reply({ goal: null });
    case "turn/start": {
      const thread = threads.get(params.threadId);
      if (thread?.cwd !== params.cwd || thread.status.type !== "idle" || params.permissions !== undefined) {
        return send({ id: frame.id, error: { code: -32602, message: "Invalid fixture turn context." } });
      }
      const turnId = `turn-${++nextTurn}`;
      const itemId = `${turnId}-assistant`;
      const approvalId = `${turnId}-approval`;
      const turn = { id: turnId, status: "inProgress", items: [
        { type: "userMessage", id: `${turnId}-user`, content: params.input },
        { type: "agentMessage", id: itemId, text: "Bonjour depuis Codex" }
      ] };
      thread.status = { type: "active" };
      pending.set(approvalId, { thread, turn, requestId: frame.id });
      send({ method: "turn/started", params: { threadId: thread.id, turn } });
      send({ method: "item/agentMessage/delta", params: {
        threadId: thread.id, turnId, itemId, delta: "Bonjour depuis Codex"
      } });
      send({ id: approvalId, method: "item/commandExecution/requestApproval", params: {
        threadId: thread.id, turnId, command: "fixture", availableDecisions: ["decline"]
      } });
      return;
    }
    case "turn/interrupt": return reply({});
  }
  const waiting = pending.get(frame.id);
  if (waiting === undefined || frame.result?.decision !== "decline") {
    throw new Error("Unexpected request or approval from the application daemon.");
  }
  complete(frame, waiting);
});

/** Returns the effective policy fields expected for isolated worktree sessions. */
function effectivePolicy(params) {
  if (!params.permissions) return {};
  return {
    cwd: params.cwd, runtimeWorkspaceRoots: params.runtimeWorkspaceRoots,
    activePermissionProfile: { id: params.permissions, extends: ":workspace" },
    sandbox: { type: "workspaceWrite", writableRoots: [], networkAccess: false,
      excludeTmpdirEnvVar: true, excludeSlashTmp: true }
  };
}
