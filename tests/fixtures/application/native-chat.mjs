import { createInterface } from "node:readline";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { gitProcessOutput } from "./native-git-process.mjs";
import { remoteFixture } from "./native-remote-files.mjs";

const transcript = process.argv[2] === "app-server" ? undefined : process.argv[2];
const threads = new Map(transcript && existsSync(transcript) ? JSON.parse(readFileSync(transcript)) : []);
const pending = new Map();
const loaded = new Set();
const runningCommands = new Set();
const remote = remoteFixture(process.env);
let nextThread = Math.max(0, ...[...threads.keys()].map(id => Number(/(?:^|-)thread-(\d+)$/.exec(id)?.[1] ?? 0)));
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
  saveHistory();
  send({ method: "turn/completed", params: { threadId: thread.id, turn } });
  send({ id: result.requestId, result: { turn } });
}

createInterface({ input: process.stdin }).on("line", (line) => {
  const frame = JSON.parse(line);
  const params = frame.params ?? {};
  const reply = (result) => send({ id: frame.id, result });
  if (remote?.filesystem(frame, send)) return;
  switch (frame.method) {
    case "initialize": {
      if (remote !== null) return reply(remote.initialize());
      const codexHome = transcript ? join(dirname(transcript), "codex-home") : "/synthetic";
      if (transcript) mkdirSync(codexHome, { recursive: true });
      return reply({ codexHome });
    }
    case "initialized": return;
    case "model/list": return reply({ data: [{ id: "fixture", model: "fixture", displayName: "Fixture" }] });
    case "account/rateLimits/read": return reply({ rateLimits: { limitId: "codex", primary: { usedPercent: 5, windowDurationMins: 300 } } });
    case "thread/list": return reply({
      data: [...threads.values()].filter(thread => Boolean(thread.archived) === Boolean(params.archived))
        .map(thread => ({ ...thread, turns: [] })), nextCursor: null
    });
    case "thread/loaded/list": return reply({ data: [...loaded], nextCursor: null });
    case "thread/backgroundTerminals/list": return reply({ data: [], nextCursor: null });
    case "thread/unsubscribe": {
      loaded.delete(params.threadId);
      return reply({ status: "unsubscribed" });
    }
    case "config/read": {
      const file = join(remote?.physical(params.cwd) ?? params.cwd, ".codex", "config.toml");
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
      const prefix = remote === null ? "" : `${remote.name}-`;
      const thread = { id: `${prefix}thread-${++nextThread}`, cwd: params.cwd, name: "Fixture conversation",
        status: { type: "idle" }, canAcceptDirectInput: true, turns: [] };
      threads.set(thread.id, thread);
      saveHistory();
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
      const policy = effectivePolicy(params);
      if (frame.method === "thread/resume" && params.permissions && fixtureData().resumeMismatch === params.cwd) {
        policy.runtimeWorkspaceRoots = [];
      }
      const includeTurns = frame.method === "thread/read" ? params.includeTurns : !params.excludeTurns;
      return reply({ thread: { ...thread, turns: includeTurns && thread.historyMode !== "paginated" ? thread.turns : [] },
        cwd: thread.cwd, ...policy });
    }
    case "thread/turns/list": {
      const thread = requireThread(params.threadId);
      const visible = params.sortDirection === "asc" ? thread.turns : [...thread.turns].reverse();
      const offset = params.cursor === null || params.cursor === undefined ? 0
        : visible.findIndex(turn => turn.id === params.cursor);
      if (offset < 0) return send({ id: frame.id, error: { code: -32602, message: "Invalid fixture cursor." } });
      const end = offset + (params.limit ?? 20);
      const data = visible.slice(offset, end).map(turn => {
        if (params.itemsView === "summary" || turn.fixtureItemPage === true) {
          return { ...turn, itemsView: "summary", items: [] };
        }
        return { ...turn, itemsView: "full" };
      });
      return reply({ data, nextCursor: visible[end]?.id ?? null });
    }
    case "thread/items/list": {
      const turn = requireThread(params.threadId).turns.find(turn => turn.id === params.turnId);
      if (!turn) throw new Error("Missing fixture turn item page.");
      return reply({ data: turn.items.map(item => ({ turnId: turn.id, item })), nextCursor: null });
    }
    case "thread/name/set": {
      requireThread(params.threadId).name = params.name;
      saveHistory();
      return reply({});
    }
    case "thread/archive":
    case "thread/unarchive": {
      const thread = requireThread(params.threadId);
      thread.archived = frame.method === "thread/archive";
      saveHistory();
      if (fixtureData().failArchiveReply === true) return lostReply(frame.id, "archive");
      return reply(thread.archived ? {} : { thread: { ...thread, turns: [] } });
    }
    case "thread/delete": {
      threads.delete(requireThread(params.threadId).id);
      loaded.delete(params.threadId);
      saveHistory();
      if (fixtureData().failDeleteReply === true) return lostReply(frame.id, "delete");
      return reply({});
    }
    case "thread/revert":
    case "thread/rollback": {
      const thread = requireThread(params.threadId);
      const paginated = frame.method === "thread/revert";
      const retained = paginated ? thread.turns.findIndex(turn => turn.id === params.beforeTurnId)
        : thread.turns.length - params.numTurns;
      if (retained < 0) throw new Error("Unexpected fixture rollback target.");
      thread.turns = thread.turns.slice(0, retained);
      saveHistory();
      if (fixtureData().failRollbackReply === true) return lostReply(frame.id, "rollback");
      return reply({ thread: { ...thread, turns: paginated ? [] : thread.turns } });
    }
    case "thread/goal/get": return reply({ goal: null });
    case "command/exec": {
      if (params.command?.join(" ") === "where.exe /q $PATH:pwsh.exe") {
        return reply({ exitCode: 1, stdout: "", stderr: "" });
      }
      throw new Error("Unexpected buffered fixture command.");
    }
    case "process/spawn": {
      const captured = gitProcessOutput(params, remote) ?? remote?.processOutput(params);
      if (captured?.disconnect) process.exit(0);
      if (captured !== undefined) {
        reply({});
        send({ method: "process/exited", params: { processHandle: params.processHandle, ...captured } });
        return;
      }
      if (params.tty === true && params.streamStdoutStderr === true && typeof params.cwd === "string") {
        runningCommands.add(params.processHandle);
        reply({});
        send({ method: "process/outputDelta", params: {
          processHandle: params.processHandle, stream: "stdout",
          deltaBase64: Buffer.from("prepared fixture\n").toString("base64"), capReached: false
        } });
        return;
      }
      if (!transcript || params.command?.[0] !== "docker") {
        return send({ id: frame.id, error: { code: -32602, message: "Unexpected fixture process." } });
      }
      const data = fixtureData();
      const command = params.command;
      let output;
      if (command.slice(0, 3).join(" ") === "docker container ls") {
        output = (data.containers ?? []).map(container => JSON.stringify(container)).join("\n");
      } else if (command[1] === "compose" && command.includes("config") && command.includes("--services")) {
        output = "fixture-service\n";
      } else if (command[1] === "compose" && command.includes("ps") && command.includes("--format")) {
        output = JSON.stringify([{ Name: "fixture-container", Service: "fixture-service", State: "running",
          Health: "healthy", ExitCode: 0, Publishers: [] }]);
      } else {
        throw new Error("Unexpected Docker fixture arguments.");
      }
      reply({});
      send({ method: "process/exited", params: {
        processHandle: params.processHandle, exitCode: data.failureDirectory === params.cwd ? 1 : 0,
        stdout: output,
        stderr: "", stdoutCapReached: data.truncated === true, stderrCapReached: false
      } });
      return;
    }
    case "process/kill": {
      if (!runningCommands.delete(params.processHandle)) throw new Error("Unexpected fixture process stop.");
      reply({});
      send({ method: "process/exited", params: {
        processHandle: params.processHandle, exitCode: 1, stdout: "", stderr: "",
        stdoutCapReached: false, stderrCapReached: false
      } });
      return;
    }
    case "turn/start": {
      const thread = threads.get(params.threadId);
      if (thread?.cwd !== params.cwd || thread.status.type !== "idle" || params.permissions !== undefined) {
        return send({ id: frame.id, error: { code: -32602, message: "Invalid fixture turn context." } });
      }
      const turnId = `turn-${++nextTurn}`;
      const itemId = `${turnId}-assistant`;
      const approvalId = `${turnId}-approval`;
      const turn = { id: turnId, status: "inProgress", startedAt: 1_800_000_000 + nextTurn, items: [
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

/** Retains the fixture rollout across engine generations. */
function saveHistory() {
  if (transcript) writeFileSync(transcript, JSON.stringify([...threads]));
}

/** Keeps requests for unknown conversations distinct from a successful empty history. */
function requireThread(id) {
  const thread = threads.get(id);
  if (!thread) throw new Error("Unexpected fixture conversation.");
  return thread;
}

/** Simulates a failure reply after the durable source mutation already happened. */
function lostReply(id, operation) {
  send({ id, error: { code: -32000, message: "Fixture lost " + operation + " acknowledgement." } });
}

/** Returns the effective policy fields expected for isolated worktree sessions. */
function effectivePolicy(params) {
  const approval = {
    approvalPolicy: params.approvalPolicy ?? "on-request", approvalsReviewer: params.approvalsReviewer ?? "user",
    sandbox: { type: "workspaceWrite", writableRoots: [], networkAccess: false,
      excludeTmpdirEnvVar: true, excludeSlashTmp: true }
  };
  if (!params.permissions) return approval;
  return { ...approval, cwd: params.cwd, runtimeWorkspaceRoots: params.runtimeWorkspaceRoots,
    activePermissionProfile: { id: params.permissions, extends: ":workspace" }
  };
}

/** Allows integration tests to change external runtime evidence without running Docker. */
function fixtureData() {
  const file = transcript && join(dirname(transcript), "docker-containers.json");
  return file && existsSync(file) ? JSON.parse(readFileSync(file, "utf8")) : {};
}
