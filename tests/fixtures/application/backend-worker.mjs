import { existsSync, writeSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";

let waitingForHost;
let waitingForSettings;
let waitingForCatalog;
let waitingForSources;
const waitingForProcesses = new Map();

/** Emits the same frames as the application worker without loading external services. */
function send(frame) {
  writeSync(1, JSON.stringify(frame) + "\n");
}

createInterface({ input: process.stdin }).on("line", (line) => {
  const frame = JSON.parse(line);
  if (frame.kind === "response" && waitingForProcesses.has(frame.id)) {
    send({ ...frame, id: waitingForProcesses.get(frame.id) });
    waitingForProcesses.delete(frame.id);
    return;
  }
  if (frame.kind === "notice" && frame.notice.type === "codex.worker") {
    send(frame);
    return;
  }
  if (frame.kind === "response" && frame.id === 4 && waitingForSources !== undefined) {
    send({ ...frame, id: waitingForSources });
    waitingForSources = undefined;
    return;
  }
  if (frame.kind === "response" && frame.id === 3 && waitingForCatalog !== undefined) {
    if (!frame.ok || frame.result !== true) throw new Error("Expected native catalogue publication");
    send({ kind: "response", id: waitingForCatalog, ok: true, result: { ok: true } });
    waitingForCatalog = undefined;
    return;
  }
  if (frame.kind === "response" && frame.id === 1 && waitingForSettings !== undefined) {
    send({ ...frame, id: waitingForSettings, result: { saved: frame.ok } });
    waitingForSettings = undefined;
    return;
  }
  if (frame.kind === "response" && frame.id === 2 && waitingForHost !== undefined) {
    send({ ...frame, id: waitingForHost });
    waitingForHost = undefined;
    return;
  }
  if (frame.kind === "request" && frame.method === "open") {
    const database = join(frame.params.userDataPath, "opencodex-cache", "opencodex-cache.sqlite");
    send({ kind: "response", id: frame.id, ok: true, result: {
      cacheAvailable: existsSync(database),
      settings: frame.params.rawSettings
    } });
    return;
  }
  if (frame.method === "error.report") {
    const { request, message } = frame.params;
    send({ kind: "notice", notice: { type: "event", event: {
      type: "error", requestType: request.type, message
    } } });
    send({ kind: "response", id: frame.id, ok: false, message });
    return;
  }
  if (frame.method === "request" && frame.params.type === "settings.update") {
    waitingForSettings = frame.id;
    send({ kind: "request", id: 1, method: "settings.save", params: frame.params.patch });
    return;
  }
  if (frame.method === "request" && frame.params.type === "app.bootstrap") {
    waitingForCatalog = frame.id;
    send({ kind: "notice", notice: { type: "event", event: { type: "app.bootstrap" } } });
    send({ kind: "request", id: 3, method: "catalog.publish" });
    return;
  }
  if (frame.method === "request" && frame.params.type === "sources.list") {
    waitingForSources = frame.id;
    send({ kind: "request", id: 4, method: "catalog.sources" });
    return;
  }
  if (frame.method === "request" && frame.params.type === "fixture.process") {
    const request = frame.params;
    const id = frame.id + 100;
    waitingForProcesses.set(id, frame.id);
    send({ kind: "request", id, method: request.method, params: request.params });
    return;
  }
  if (frame.method === "request" && frame.params.type === "projects.pickDirectory") {
    waitingForHost = frame.id;
    send({ kind: "notice", notice: { type: "event", event: { type: "connection.status", status: "starting" } } });
    send({ kind: "request", id: 2, method: "host.request", params: { type: "pickProjectDirectory", mode: "open" } });
    return;
  }
  send({ kind: "response", id: frame.id, ok: false, message: "The synthetic worker cannot serve this request." });
});
