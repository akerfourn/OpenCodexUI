import { createInterface } from "node:readline";

const threads = new Map();
const pending = new Map();
let nextThread = 0;
let nextTurn = 0;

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
    case "thread/start": {
      const thread = { id: `thread-${++nextThread}`, cwd: params.cwd, name: "Fixture conversation",
        status: { type: "idle" }, canAcceptDirectInput: true, turns: [] };
      threads.set(thread.id, thread);
      return reply({ thread, model: "fixture", reasoningEffort: "medium" });
    }
    case "thread/read":
    case "thread/resume": {
      const thread = threads.get(params.threadId);
      if (thread === undefined) {
        return send({ id: frame.id, error: { code: -32602, message: "Thread not found." } });
      }
      return reply({ thread, cwd: thread.cwd });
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
