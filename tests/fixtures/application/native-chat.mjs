import { createInterface } from "node:readline";
import { appendFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { startActiveTurn, steerActiveTurn } from "./native-active-turn.mjs";
import { gitProcessOutput } from "./native-git-process.mjs";
import { fileHelperFixture } from "./native-file-helper.mjs";
import { pluginFixture } from "./native-plugin.mjs";
import { remoteFixture } from "./native-remote-files.mjs";

const transcript = process.argv[2] === "app-server" ? undefined : process.argv[2];
const trustFile = transcript && join(dirname(transcript), "trust-fixture.json");
const threads = new Map(transcript && existsSync(transcript) ? JSON.parse(readFileSync(transcript)) : []);
const pending = new Map();
const loaded = new Set();
const threadSettings = new Map();
const threadGoals = new Map();
const pendingCompactions = new Map();
const runningCommands = new Map();
const processStdin = new Map();
const remote = remoteFixture(process.env);
const fileHelper = fileHelperFixture(remote, process.env.OPENCODEX_TEST_REMOTE_FILE_DAEMON);
const plugins = pluginFixture(transcript && dirname(transcript), () => fixtureData().plugins);
let nextThread = Math.max(0, ...[...threads.keys()].map(id => Number(/(?:^|-)thread-(\d+)$/.exec(id)?.[1] ?? 0)));
let nextTurn = [...threads.values()].reduce((count, thread) => count + thread.turns.length, 0);
let resetConsumed = false;

if (process.argv[3] === "--version") {
  writeFileSync(1, `codex-cli ${fixtureData().codexVersion ?? "0.148.0"}\n`);
  process.exit(0);
}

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
  if (fixtureData().usageHistory === true) {
    const breakdown = { totalTokens: 150, inputTokens: 120, cachedInputTokens: 10, outputTokens: 30, reasoningOutputTokens: 6 };
    const usage = { method: "thread/tokenUsage/updated", params: { threadId: thread.id, turnId: turn.id,
      tokenUsage: { total: breakdown, last: breakdown, modelContextWindow: 1000 } } };
    send(usage);
    send(usage);
    send({ method: "account/rateLimits/updated", params: {
      rateLimits: { limitId: "codex", primary: { usedPercent: 9, windowDurationMins: 300 } }
    } });
  }
  send({ method: "turn/completed", params: { threadId: thread.id, turn } });
  send({ id: result.requestId, result: { turn } });
}

createInterface({ input: process.stdin }).on("line", (line) => {
  const frame = JSON.parse(line);
  const params = frame.params ?? {};
  const reply = (result) => send({ id: frame.id, result });
  if (remote?.filesystem(frame, send)) return;
  if (plugins(frame, send)) return;
  switch (frame.method) {
    case "initialize": {
      if (remote !== null) return reply(remote.initialize());
      const codexHome = transcript ? join(dirname(transcript), "codex-home") : "/synthetic";
      if (transcript) mkdirSync(codexHome, { recursive: true });
      if (transcript && fixtureData().recordSourcePid === true) {
        writeFileSync(join(dirname(transcript), "codex-fixture-pid.txt"), String(process.pid));
      }
      reply({ codexHome, userAgent: `codex-fixture/${fixtureData().codexVersion ?? "0.148.0"}` });
      const fixture = trustFixture();
      if (fixture && !fixture.trusted) {
        process.stderr.write([
          "Project-local config, hooks, and exec policies are disabled.",
          `    1. ${join(fixture.path, ".codex")}`,
          `    Please add ${fixture.path} as a trusted project in ${join(codexHome, "config.toml")}.`,
          ""
        ].join("\n"));
      }
      return;
    }
    case "initialized": return;
    case "model/list": return reply({ data: [{ id: "fixture", model: "fixture", displayName: "Fixture" }] });
    case "account/rateLimits/read": return reply({ rateLimits: {
      limitId: "codex", primary: { usedPercent: resetConsumed ? 2 : 5, windowDurationMins: 300 }
    } });
    case "account/rateLimitResetCredit/consume": {
      if (fixtureData().usageHistory !== true || params.creditId !== "fixture-credit" || params.idempotencyKey !== "fixture-attempt") {
        return send({ id: frame.id, error: { code: -32602, message: "Unexpected reset request" } });
      }
      if (resetConsumed) return reply({ outcome: "alreadyRedeemed" });
      resetConsumed = true;
      return reply({ outcome: "reset" });
    }
    case "fs/createDirectory": {
      if (!discussionDirectory(params.path) || params.recursive !== true) {
        throw new Error("Expected a managed fixture discussion directory.");
      }
      if (fixtureData().holdDiscussionSetup === true) {
        writeFileSync(join(dirname(transcript), "discussion-waiting.txt"), params.path);
        return;
      }
      mkdirSync(params.path, { recursive: true });
      return reply({});
    }
    case "thread/list": {
      const directories = Array.isArray(params.cwd) ? params.cwd : [params.cwd];
      const visible = [...threads.values()].filter(thread => !thread.ephemeral
        && Boolean(thread.archived) === Boolean(params.archived)
        && (!directories.some(discussionDirectory) || directories.includes(thread.cwd)));
      if (typeof params.ancestorThreadId === "string") {
        if (fixtureData().failSubAgentRead === true) {
          return send({ id: frame.id, error: { code: -32603, message: "Fixture sub-agent source unavailable." } });
        }
        if (!params.sourceKinds?.includes("subAgentThreadSpawn")) throw new Error("Missing sub-agent source filter.");
        const descendants = visible.filter(thread => fixtureDescendsFrom(thread, params.ancestorThreadId));
        const offset = params.cursor === "agent-2" ? 1 : 0;
        return reply({ data: descendants.slice(offset, offset + 1).map(thread => ({ ...thread, turns: [] })),
          nextCursor: offset + 1 < descendants.length ? "agent-2" : null });
      }
      const observedArchiveCwd = fixtureData().archivedThreadCwd;
      return reply({ data: visible.map(thread => ({ ...thread, turns: [],
        cwd: thread.archived && typeof observedArchiveCwd === "string" ? observedArchiveCwd : thread.cwd })), nextCursor: null });
    }
    case "thread/loaded/list": return reply({ data: [...loaded], nextCursor: null });
    case "thread/backgroundTerminals/list": return reply({ data: [], nextCursor: null });
    case "thread/unsubscribe": {
      loaded.delete(params.threadId);
      if (threads.get(params.threadId)?.ephemeral === true) threads.delete(params.threadId);
      return reply({ status: "unsubscribed" });
    }
    case "config/read": {
      if (params.includeLayers === true && fixtureData().browserUserConfig === true) {
        return reply({ config: {}, layers: [{ name: { type: "user", file: join(dirname(transcript), "codex-home", "config.toml") } }] });
      }
      const file = join(remote?.physical(params.cwd) ?? params.cwd, ".codex", "config.toml");
      const data = existsSync(file) ? readFileSync(file, "utf8") : "";
      const id = /^default_permissions = "([^"]+)"/m.exec(data)?.[1];
      const permissions = id ? { [id]: fixtureProfile(data, params.cwd) } : {};
      const fixture = trustFixture();
      if (fixture && fixture.path === params.cwd) {
        const projects = fixture.trusted ? { [params.cwd]: { trust_level: "trusted" } } : {};
        const file = join(dirname(transcript), "codex-home", "config.toml");
        return reply({ config: { default_permissions: id ?? null, permissions, projects },
          layers: [{ name: { type: "user", file }, version: "trust-fixture-v1", config: { projects } }]
        });
      }
      return reply({ config: { default_permissions: id ?? null, permissions,
        projects: { [params.cwd]: { trust_level: "trusted" } } } });
    }
    case "config/batchWrite": {
      const fixture = trustFixture();
      const file = join(dirname(transcript), "codex-home", "config.toml");
      const edit = params.edits?.[0];
      if (!fixture || params.filePath !== file || params.expectedVersion !== "trust-fixture-v1"
        || params.reloadUserConfig !== true || params.edits?.length !== 1
        || edit.keyPath !== `projects.${JSON.stringify(fixture.path)}.trust_level`
        || edit.value !== "trusted" || edit.mergeStrategy !== "upsert") {
        throw new Error("Unexpected project trust edit.");
      }
      writeFileSync(trustFile, JSON.stringify({ ...fixture, trusted: true }));
      return reply({ status: "ok", filePath: file, version: "trust-fixture-v2" });
    }
    case "thread/start": {
      const discussion = discussionDirectory(params.cwd);
      const interruption = discussion ? fixtureData().discussionStart : undefined;
      if (discussion) appendFileSync(join(dirname(transcript), "discussion-starts.txt"), `${params.cwd}\n`);
      if (interruption === "errorBefore") return lostReply(frame.id, "discussion creation");
      const prefix = remote === null ? "" : `${remote.name}-`;
      const thread = { id: `${prefix}thread-${++nextThread}`, cwd: params.cwd, name: "Fixture conversation",
        status: { type: "idle" }, canAcceptDirectInput: true, turns: [] };
      if (params.ephemeral === true) thread.ephemeral = true;
      threads.set(thread.id, thread);
      saveHistory();
      if (interruption === "disconnectAfter") process.exit(0);
      loaded.add(thread.id);
      return reply({ thread, model: "fixture", reasoningEffort: "medium", ...effectivePolicy(params) });
    }
    case "thread/read":
    case "thread/resume": {
      const thread = threads.get(params.threadId);
      if (thread === undefined) {
        return send({ id: frame.id, error: { code: -32602, message: "Thread not found." } });
      }
      if (frame.method === "thread/resume" && thread.archived) {
        return send({ id: frame.id, error: { code: -32602, message: "Restore the archived conversation before resuming it." } });
      }
      if (frame.method === "thread/read" && fixtureData().completeCompaction === thread.id) {
        const turn = pendingCompactions.get(thread.id);
        if (turn !== undefined) {
          pendingCompactions.delete(thread.id);
          finishMaintenance(thread, turn);
        }
      }
      if (frame.method === "thread/read" && fixtureData().subAgentsFor === thread.id) {
        announceSubAgents(thread);
      }
      if (frame.method === "thread/resume") {
        loaded.add(thread.id);
        if (params.permissions && params.cwd) thread.cwd = params.cwd;
      }
      const policy = effectivePolicy(params);
      if (frame.method === "thread/resume" && params.permissions && fixtureData().resumeMismatch === params.cwd) {
        policy.runtimeWorkspaceRoots = [];
      }
      if (frame.method === "thread/resume" && !params.permissions) {
        Object.assign(policy, threadSettings.get(thread.id));
        if (typeof fixtureData().currentPermissionProfile === "string") {
          policy.activePermissionProfile = { id: fixtureData().currentPermissionProfile };
        }
      }
      const includeTurns = frame.method === "thread/read" ? params.includeTurns : !params.excludeTurns;
      const observedCwd = frame.method === "thread/read"
        ? fixtureData().threadReadCwd ?? thread.cwd
        : fixtureData().threadResumeCwd ?? thread.cwd;
      return reply({ thread: { ...thread, cwd: observedCwd, turns: includeTurns && thread.historyMode !== "paginated" ? thread.turns : [] },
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
    case "thread/settings/update": {
      const thread = requireThread(params.threadId);
      if (!loaded.has(thread.id) || thread.status.type !== "idle") throw new Error("Expected an idle conversation.");
      if (transcript) writeFileSync(join(dirname(transcript), "thread-settings-applied.json"), JSON.stringify(params));
      if (fixtureData().ignoreThreadSettingsUpdate !== true) {
        const previous = threadSettings.get(thread.id) ?? {};
        const next = { ...previous, approvalsReviewer: params.approvalsReviewer };
        if (params.sandboxPolicy !== undefined) next.sandbox = params.sandboxPolicy;
        threadSettings.set(thread.id, next);
      }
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
    case "thread/goal/get": return reply({ goal: threadGoals.get(params.threadId) ?? null });
    case "thread/goal/set": {
      if (!threads.has(params.threadId) || (params.status === "active" && !loaded.has(params.threadId))) {
        throw new Error("Goal activation requires the same thread to be loaded.");
      }
      const current = threadGoals.get(params.threadId);
      const goal = {
        threadId: params.threadId,
        objective: params.objective ?? current?.objective ?? "",
        status: params.status ?? current?.status ?? "active",
        tokenBudget: Object.hasOwn(params, "tokenBudget") ? params.tokenBudget : current?.tokenBudget ?? null,
        tokensUsed: 0, timeUsedSeconds: 0, createdAt: 1515, updatedAt: 1516
      };
      threadGoals.set(params.threadId, goal);
      send({ method: "thread/goal/updated", params: { threadId: params.threadId, goal } });
      return reply({ goal });
    }
    case "thread/goal/clear": {
      const cleared = threadGoals.delete(params.threadId);
      if (cleared) send({ method: "thread/goal/cleared", params: { threadId: params.threadId } });
      return reply({ cleared });
    }
    case "review/start": {
      if (params.delivery !== "inline" || params.target?.type !== "uncommittedChanges") {
        throw new Error("Expected an inline review of local changes.");
      }
      const thread = requireThread(params.threadId);
      const turn = startMaintenance(thread, "review");
      finishMaintenance(thread, turn);
      return reply({ reviewThreadId: thread.id, turn });
    }
    case "thread/compact/start": {
      const thread = requireThread(params.threadId);
      const turn = startMaintenance(thread, "compact");
      pendingCompactions.set(thread.id, turn);
      return reply({});
    }
    case "command/exec": {
      if (params.command?.join(" ") === "where.exe /q $PATH:pwsh.exe") {
        return reply({ exitCode: 1, stdout: "", stderr: "" });
      }
      const policyIndex = params.command?.indexOf("execpolicy") ?? -1;
      if (policyIndex >= 0) {
        const [check, pretty, rules, file, separator, ...command] = params.command.slice(policyIndex + 1);
        const ruleText = readFileSync(file, "utf8");
        if (check !== "check" || pretty !== "--pretty" || rules !== "--rules" || separator !== "--"
          || !ruleText.includes('pattern = ["printf"],') || JSON.stringify(command) !== '["printf","a b","$literal"]') {
          throw new Error("Unexpected policy checker arguments.");
        }
        return reply({ exitCode: 0, stdout: JSON.stringify({ decision: "prompt", matchedRules: [
          { prefixRuleMatch: { matchedPrefix: ["printf"], decision: "prompt", justification: "Review" } }
        ] }), stderr: "" });
      }
      throw new Error("Unexpected buffered fixture command.");
    }
    case "process/spawn": {
      if (params.streamStdin === true && (params.command?.includes("check-ignore") || fileHelper?.accepts(params)
          || remote?.acceptsConfigUpdate?.(params) || remote?.acceptsWindowsInput?.(params))) {
        processStdin.set(params.processHandle, { params, chunks: [] });
        return reply({});
      }
      const captured = gitProcessOutput(params, remote) ?? fileHelper?.setup(params) ?? remote?.processOutput(params);
      if (captured?.disconnect) process.exit(0);
      if (captured !== undefined) {
        reply({});
        send({ method: "process/exited", params: { processHandle: params.processHandle, ...captured } });
        return;
      }
      if (params.tty === true && params.streamStdoutStderr === true && typeof params.cwd === "string") {
        const script = fixtureScript(params.command);
        const deferReply = script.startsWith("fixture wait for kill");
        runningCommands.set(params.processHandle, { replyId: deferReply ? frame.id : null, script });
        if (!deferReply) reply({});
        const output = script.startsWith("fixture stream")
          ? [Buffer.from("one \u001b[3"), Buffer.from([0x31, 0x6d, 0xf0, 0x9f]), Buffer.from([0x90, 0x88, 0x0a])]
          : [Buffer.from("prepared fixture\n")];
        for (const bytes of output) {
          send({ method: "process/outputDelta", params: {
            processHandle: params.processHandle, stream: "stdout",
            deltaBase64: bytes.toString("base64"), capReached: false
          } });
        }
        return;
      }
      if (!transcript || params.command?.[0] !== "docker") {
        return send({ id: frame.id, error: { code: -32602, message: "Unexpected fixture process." } });
      }
      const data = fixtureData();
      const command = params.command;
      let output;
      let stderr = "";
      if (command.slice(0, 3).join(" ") === "docker container ls") {
        output = (data.containers ?? []).map(container => JSON.stringify(container)).join("\n");
      } else if (command[1] === "compose" && command.includes("config") && command.includes("--services")) {
        output = "fixture-service\n";
      } else if (command[1] === "compose" && command.includes("ps") && command.includes("--format")) {
        output = JSON.stringify([{ Name: "fixture-container", Service: "fixture-service", State: "running",
          Health: "healthy", ExitCode: 0, Publishers: [] }]);
      } else if (data.composeActions === true && command[1] === "compose") {
        const [projectDirectory, cwd, option, file, namespaceOption, namespace, action, ...args] = command.slice(2);
        if (projectDirectory !== "--project-directory" || cwd !== params.cwd ||
          option !== "--file" || file !== "compose.yaml" || namespaceOption !== "--project-name" ||
          !/^opencodex-[0-9a-f]{24}$/u.test(namespace) || args.at(-1) !== "fixture-service") {
          throw new Error("Unexpected Compose workspace identity.");
        }
        const expected = action === "up" ? ["--detach", "fixture-service"]
          : action === "logs" ? ["--no-color", "--tail", "20", "fixture-service"]
          : ["fixture-service"];
        if (!["up", "stop", "restart", "logs"].includes(action) || JSON.stringify(args) !== JSON.stringify(expected)) {
          throw new Error("Unexpected Compose fixture action.");
        }
        output = action === "logs" ? "service output\n" : "";
        stderr = action === "logs" ? "service diagnostic\n" : "";
      } else {
        throw new Error("Unexpected Docker fixture arguments.");
      }
      reply({});
      send({ method: "process/exited", params: {
        processHandle: params.processHandle, exitCode: data.failureDirectory === params.cwd ? 1 : 0,
        stdout: output,
        stderr, stdoutCapReached: data.truncated === true, stderrCapReached: false
      } });
      return;
    }
    case "process/writeStdin": {
      const waiting = processStdin.get(params.processHandle);
      if (!waiting) throw new Error("Unexpected fixture process input.");
      if (params.deltaBase64 !== undefined) waiting.chunks.push(Buffer.from(params.deltaBase64, "base64"));
      if (params.closeStdin !== true) return reply({});
      processStdin.delete(params.processHandle);
      const input = Buffer.concat(waiting.chunks);
      let result;
      if (remote?.acceptsWindowsInput?.(waiting.params)) {
        result = remote.processOutput(waiting.params, input);
      } else if (remote?.acceptsConfigUpdate?.(waiting.params)) {
        result = remote.updateConfig(waiting.params, input);
      } else if (fileHelper?.accepts(waiting.params)) {
        result = fileHelper.run(waiting.params, input);
      } else {
        result = gitProcessOutput(waiting.params, remote, input);
      }
      if (result?.disconnect) process.exit(0);
      if (result === undefined) throw new Error("Buffered fixture process requires an isolated checkout.");
      reply({});
      return send({ method: "process/exited", params: { processHandle: params.processHandle, ...result } });
    }
    case "process/kill": {
      const active = runningCommands.get(params.processHandle);
      runningCommands.delete(params.processHandle);
      if (active === undefined || active.script.startsWith("fixture gone")) {
        return send({ id: frame.id, error: {
          code: -32602, message: `no active process for process handle "${params.processHandle}"`
        } });
      }
      if (active.replyId !== null) send({ id: active.replyId, result: {} });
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
      if (thread.ephemeral === true) return completePrivateTurn(frame.id, thread, turnId, params);
      const fixture = fixtureData();
      const clientId = params.clientUserMessageId;
      if (clientId && fixture.loseStartReply) {
        thread.historyMode = "paginated";
        const turn = { id: turnId, items: [], fixtureItemPage: true };
        return disconnectAfterSend(thread, turn, params, fixture.loseStartReply);
      }
      if (fixture.activeTurnSnapshots === true) {
        return startActiveTurn({ thread, turnId, clientId, input: params.input, requestId: frame.id, pending, send });
      }
      const itemId = `${turnId}-assistant`;
      const approvalId = `${turnId}-approval`;
      const turn = { id: turnId, status: "inProgress", startedAt: 1_800_000_000 + nextTurn, items: [
        { type: "userMessage", id: `${turnId}-user`, clientId, content: params.input },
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
    case "turn/steer": {
      const active = [...pending.values()].find((entry) =>
        entry.thread.id === params.threadId && entry.turn.id === params.expectedTurnId
      );
      if (!active) return send({ id: frame.id, error: { code: -32602, message: "No matching active fixture turn" } });
      if (params.clientUserMessageId && fixtureData().loseSteerReply === true) {
        return disconnectAfterSend(active.thread, active.turn, params, "correlated");
      }
      if (active.snapshot !== undefined) {
        steerActiveTurn(active, params.input, params.clientUserMessageId, send);
      }
      return reply({ turnId: active.turn.id });
    }
    case "turn/interrupt": return reply({});
  }
  const waiting = pending.get(frame.id);
  if (waiting === undefined || frame.result?.decision !== "decline") {
    throw new Error("Unexpected request or approval from the application daemon.");
  }
  complete(frame, waiting);
});

/** Persists source history while losing the response and all matching live notifications. */
function disconnectAfterSend(thread, turn, params, evidence) {
  const clientId = evidence === "correlated" ? params.clientUserMessageId : null;
  turn.items.push({ type: "userMessage", id: `${turn.id}-unobserved-user`, clientId, content: params.input });
  turn.status = "completed";
  thread.status = { type: "idle" };
  thread.turns.push(turn);
  saveHistory();
  process.exit(0);
}

/** Limits local fixture directory creation and start tracking to its own discussion drafts. */
function discussionDirectory(path) {
  return transcript !== undefined && typeof path === "string"
    && dirname(path) === join(dirname(transcript), "codex-home", "opencodex-ui", "discussions");
}

/** Reads the fixture marker whether the command shell is POSIX or PowerShell. */
function fixtureScript(argv) {
  const encoded = argv?.indexOf("-EncodedCommand") ?? -1;
  return encoded < 0 ? argv?.[2] ?? "" : Buffer.from(argv[encoded + 1], "base64").toString("utf16le");
}

/** Starts a controlled review or compaction before its response is delivered. */
function startMaintenance(thread, operation) {
  const turn = { id: `${operation}-${++nextTurn}`, status: "inProgress", items: [] };
  thread.status = { type: "active" };
  send({ method: "turn/started", params: { threadId: thread.id, turn } });
  return turn;
}

/** Publishes a terminal maintenance turn independently of the original request's reply. */
function finishMaintenance(thread, turn) {
  thread.status = { type: "idle" };
  turn.status = "completed";
  const item = turn.id.startsWith("review-")
    ? { id: turn.id + "-item", type: "exitedReviewMode", review: "Review findings." }
    : { id: turn.id + "-item", type: "contextCompaction" };
  turn.items.push(item);
  send({ method: "item/completed", params: { threadId: thread.id, turnId: turn.id, item } });
  thread.turns.push(turn);
  saveHistory();
  send({ method: "turn/completed", params: { threadId: thread.id, turn } });
}

/** Publishes a live child and exposes its descendant through the paginated catalogue. */
function announceSubAgents(parent) {
  const childId = `${parent.id}/child`;
  if (threads.has(childId)) return;
  const child = fixtureSubAgent(parent, childId, "/child", 2);
  const leaf = fixtureSubAgent(child, `${childId}/leaf`, "/child/leaf", 1);
  threads.set(child.id, child);
  threads.set(leaf.id, leaf);
  saveHistory();
  send({ method: "thread/started", params: { thread: { ...child, turns: [] } } });
}

/** Returns deterministic Codex metadata and readonly history for a spawned child. */
function fixtureSubAgent(parent, id, agentPath, time) {
  return { ...parent, id, name: agentPath, parentThreadId: parent.id, threadSource: "subAgentThreadSpawn",
    source: { subagent: { thread_spawn: { parent_thread_id: parent.id, agent_path: agentPath } } },
    updatedAt: 1740000000 + time, status: { type: "idle" }, canAcceptDirectInput: false,
    turns: [{ id: `${id}/turn`, status: "completed", items: [
      { type: "agentMessage", id: `${id}/answer`, text: "Readonly sub-agent result." }
    ] }] };
}

/** Resolves the fixture catalogue's ancestor filter without exposing unrelated chats. */
function fixtureDescendsFrom(thread, ancestor) {
  for (let parent = thread.parentThreadId; parent !== undefined; parent = threads.get(parent)?.parentThreadId) {
    if (parent === ancestor) return true;
  }
  return false;
}

/** Retains the fixture rollout across engine generations. */
function saveHistory() {
  if (transcript) writeFileSync(transcript, JSON.stringify([...threads].filter(([, thread]) => !thread.ephemeral)));
}

/** Emits a streamed structured result before the turn acknowledgement. */
function completePrivateTurn(requestId, thread, turnId, params) {
  const root = process.env.OPENCODEX_TEST_GIT_ROOT;
  if (root !== undefined) writeFileSync(join(root, "fixture-commit-turn.json"), JSON.stringify(params));
  const context = { threadId: thread.id, turnId };
  const itemId = turnId + "-private-message";
  const turn = { id: turnId, status: "completed", items: [] };
  if (params.model === "fixture-failed-generation") {
    turn.status = "failed";
    turn.error = { message: "The test model could not generate a message." };
  } else {
    send({ method: "item/started", params: { ...context, item: { type: "agentMessage", id: itemId,
      phase: "final_answer", text: "" } } });
    for (const delta of ['{"message":', '"Documenter les changements"}']) {
      send({ method: "item/agentMessage/delta", params: { ...context, itemId, delta } });
    }
  }
  send({ method: "turn/completed", params: { threadId: thread.id, turn } });
  send({ id: requestId, result: { turn } });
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
  const policy = params.config?.[`permissions.${params.permissions}`];
  approval.sandbox.writableRoots = Object.entries(policy?.filesystem ?? {}).filter(([path, access]) => {
    return access === "write" && !path.startsWith(":") && !path.includes("*");
  }).map(([path]) => path);
  return { ...approval, cwd: params.cwd, runtimeWorkspaceRoots: params.runtimeWorkspaceRoots,
    activePermissionProfile: { id: params.permissions, extends: ":workspace" }
  };
}

/** Allows integration tests to change external runtime evidence without running Docker. */
function fixtureData() {
  const file = transcript && join(dirname(transcript), "docker-containers.json");
  return file && existsSync(file) ? JSON.parse(readFileSync(file, "utf8")) : {};
}

/** Provides isolated source state for the project trust route. */
function trustFixture() {
  return trustFile && existsSync(trustFile) ? JSON.parse(readFileSync(trustFile, "utf8")) : undefined;
}

/** Reads the small managed TOML shape used by sandbox tests. */
function fixtureProfile(data, cwd) {
  const root = /^("(?:[^"\\]|\\.)+") = true$/m.exec(data)?.[1];
  const network = /^enabled = (true|false)$/m.exec(data)?.[1];
  const block = /^\[permissions\..+\.filesystem\]\r?\n((?:".+\r?\n)*)/m.exec(data)?.[1] ?? "";
  const filesystem = Object.fromEntries([...block.matchAll(/^("(?:[^"\\]|\\.)+") = ("\w+")\r?$/gm)]
    .map(([, key, value]) => [JSON.parse(key), JSON.parse(value)]));
  return {
    description: "OpenCodexUI project context.", extends: ":workspace",
    workspace_roots: { [root ? JSON.parse(root) : cwd]: true },
    filesystem,
    ...(network === undefined ? {} : { network: { enabled: network === "true" } })
  };
}
