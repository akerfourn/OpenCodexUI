import { deepEqual, equal } from "node:assert/strict";
import { test } from "node:test";

import { applyReplay, createTranscript, prependHistory } from "../transcript.mjs";

const position = revision => ({ streamId: "stream", revision });
const userItem = { id: "user", role: "user", content: "Bonjour" };
const active = {
  id: "active",
  status: "inProgress",
  items: [userItem, { id: "answer", role: "assistant", content: "Début" }]
};

test("replay applies text once and advances past hidden local events", () => {
  const transcript = createTranscript({
    history: { turns: [], nextCursor: null },
    snapshot: { turn: structuredClone(active), pendingApprovals: [], position: position(1) }
  });
  const events = [
    { position: position(2), change: null },
    { position: position(3), change: { kind: "text", turnId: "active", itemId: "answer", delta: " de réponse." } }
  ];

  equal(applyReplay(transcript, events), "changed");
  equal(applyReplay(transcript, events), "unchanged");
  equal(transcript.turns.get("active").items[1].content, "Début de réponse.");
  equal(applyReplay(transcript, [{ position: position(5), change: null }]), "reload");
  deepEqual(transcript.position, position(3));
});

test("an older overlapping page preserves live messages and the daemon's order", () => {
  const transcript = createTranscript({
    history: { turns: [], nextCursor: "first" },
    snapshot: { turn: structuredClone(active), pendingApprovals: [], position: position(1) }
  });

  prependHistory(transcript, {
    turns: [{ id: "older", items: [] }, { id: "active", items: [userItem] }],
    nextCursor: null
  });

  deepEqual([...transcript.turns.keys()], ["older", "active"]);
  deepEqual(transcript.turns.get("active"), active);
  equal(transcript.cursor, null);
});
