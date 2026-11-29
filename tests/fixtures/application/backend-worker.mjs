import { writeSync } from "node:fs";
import { createInterface } from "node:readline";

let waitingForHost;
let waitingForSettings;

/** Emits the same frames as the application worker without loading external services. */
function send(frame) {
  writeSync(1, JSON.stringify(frame) + "\n");
}

createInterface({ input: process.stdin }).on("line", (line) => {
  const frame = JSON.parse(line);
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
    send({ kind: "response", id: frame.id, ok: true, result: frame.params.rawSettings });
    return;
  }
  if (frame.method === "request" && frame.params.type === "settings.update") {
    waitingForSettings = frame.id;
    send({ kind: "request", id: 1, method: "settings.save", params: frame.params.patch });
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
