import assert from "node:assert/strict";
import { appendFileSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";

const directory = process.argv[2];
if (process.argv[3] === "--version") {
  process.stdout.write("codex-cli 0.148.0\n");
  process.exit(0);
}

const threadId = "fixture-dictation";
let dictation = false;
let scenario;
let chunks = 0;
let ready = false;

/** Publishes a fake app-server message over the same stdio wire as Codex. */
function send(fields) {
  process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", ...fields })}\n`);
}

/** Adds a fixture-only observation without retaining audio or transcripts. */
function record(fields) {
  appendFileSync(join(directory, "dictation-observations.jsonl"), `${JSON.stringify({ scenario, ...fields })}\n`);
}

/** Routes only the operations expected from an isolated recording or the main source. */
const reader = createInterface({ input: process.stdin });
reader.on("line", (line) => {
  const frame = JSON.parse(line);
  const { params = {} } = frame;
  const reply = (result = {}) => send({ id: frame.id, result });
  const notify = (method, fields = {}) => send({ method, params: { threadId, ...fields } });
  switch (frame.method) {
    case "initialize": {
      dictation = params.clientInfo.name === "OpenCodexUI_dictation";
      if (dictation) {
        scenario = JSON.parse(readFileSync(join(directory, "dictation-scenario.json"), "utf8"));
        assert.equal(params.capabilities.experimentalApi, true);
        record({ stage: "initialize", pid: process.pid });
        if (scenario === "hold-initialize") return;
        process.stderr.write("Fixture private source diagnostic\n");
      }
      return reply({ codexHome: directory, userAgent: "codex-fixture/0.148.0" });
    }
    case "initialized": return;
    case "model/list":
      assert.equal(dictation, false);
      return reply({ data: [{ id: "fixture", model: "fixture", displayName: "Fixture" }] });
    case "thread/start":
      assert.equal(dictation, true);
      assert.equal(params.cwd, directory);
      assert.equal(params.ephemeral, true);
      assert.equal(params.approvalPolicy, "never");
      assert.equal(params.sandbox, "read-only");
      assert.equal(params.config["features.apps"], false);
      assert.equal(params.config["realtime.type"], "transcription");
      assert.equal(params.config.web_search, "disabled");
      assert.deepEqual(params.config.mcp_servers, {});
      record({ stage: "thread" });
      return reply({ thread: { id: threadId } });
    case "thread/realtime/start":
      assert.deepEqual(params, { threadId, outputModality: "text", version: "v2", transport: { type: "websocket" },
        includeStartupContext: false, clientManagedHandoffs: true, flushTranscriptTailOnSessionEnd: false });
      record({ stage: "realtime" });
      if (scenario === "start-error") {
        reply();
        return notify("thread/realtime/error", { message: "Fixture Codex requires API key auth." });
      }
      if (scenario === "turn") {
        reply();
        return notify("turn/started", { turn: { id: "unexpected" } });
      }
      if (scenario === "tool") {
        reply();
        return send({ id: 401, method: "item/commandExecution/requestApproval", params: { threadId, itemId: "unexpected" } });
      }
      ready = true;
      if (scenario === "ready-before-ack") {
        notify("thread/realtime/started");
        return reply();
      }
      reply();
      return notify("thread/realtime/started");
    case "thread/realtime/appendAudio": {
      assert.equal(ready, true);
      assert.equal(params.threadId, threadId);
      const { audio } = params;
      const pcm = Buffer.from(audio.data, "base64");
      assert.equal(audio.sampleRate, 24_000);
      assert.equal(audio.numChannels, 1);
      assert.equal(audio.samplesPerChannel, pcm.length / 2);
      chunks += 1;
      if (chunks === 1) {
        assert.deepEqual(Array.from({ length: 6 }, (_, index) => pcm.readInt16LE(index * 2)), [-3, -2, 0, 4, 5, 5]);
      }
      record({ stage: "audio", bytes: pcm.length });
      if (chunks === 3) {
        notify("thread/realtime/transcript/done", { role: "assistant", text: "Private fixture assistant audio result" });
        notify("thread/realtime/transcript/done", { role: "user", text: "Bonjour" });
        notify("thread/realtime/transcript/delta", { role: "user", delta: " la" });
        notify("thread/realtime/transcript/done", { role: "user", text: "la suite" });
      }
      return reply();
    }
    case undefined:
      assert.equal(frame.id, 401);
      assert.equal(frame.error.message, "Tools are unavailable during dictation.");
      record({ stage: "tool-rejected" });
      return;
    default:
      throw new Error(`Unexpected dictation fixture method ${frame.method}`);
  }
});

reader.on("close", () => {
  if (dictation) record({ stage: "closed" });
});
