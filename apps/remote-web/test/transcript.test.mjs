import { deepEqual, equal } from "node:assert/strict";
import { test } from "node:test";

import { buildChatTurnStructure } from "../../../packages/opencodex-ui/src/stores/chat/chatTurnStructure.mjs";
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

test("snapshot groups commentary and activities around distinct steering messages", () => {
  const turn = {
    id: "history",
    items: [
      userItem,
      { id: "comment", role: "assistant", phase: "commentary", content: "Je vérifie." },
      { id: "steer-1000-aa", role: "user", kind: "steer", content: "Précision" },
      { id: "steer-one", role: "user", content: "Précision" },
      { id: "summary", role: "reasoning", content: "Résumé du modèle." },
      { id: "steer-two", role: "user", content: "Précision" },
      { id: "prelude", role: "assistant", phase: "commentary", content: "Voilà le résultat." },
      { id: "answer", role: "assistant", phase: "final_answer", content: "Voilà le résultat." }
    ],
    activities: [
      { before: 2, item: { id: "command", role: "activity", kind: "commandExecution", content: "" } },
      { before: 7, item: { id: "file", role: "activity", kind: "fileChange", content: "" } }
    ]
  };
  const transcript = createTranscript({
    history: { turns: [turn], nextCursor: null },
    snapshot: { turn: null, pendingApprovals: [], position: position(0) }
  });

  const { subTurns } = buildChatTurnStructure(transcript.turns.get("history"));
  deepEqual(subTurns.map(subTurn => subTurn.userMessage.id), ["user", "steer-one", "steer-two"]);
  deepEqual(subTurns.map(subTurn => subTurn.reasoningItems.map(item => item.id)), [
    ["comment", "command"], ["summary"], ["file"]
  ]);
  equal(subTurns[1].userMessage.kind, "steer");
  equal(subTurns[2].assistantAnswer.content, "Voilà le résultat.");
});

test("live revisions retain activity identity and honor a phase added by a text fragment", () => {
  const transcript = createTranscript({
    history: { turns: [], nextCursor: null },
    snapshot: { turn: active, pendingApprovals: [], position: position(1) }
  });
  const activity = {
    turnId: "active",
    item: { id: "file", role: "activity", kind: "fileChange", content: "", running: true }
  };
  const events = [
    { position: position(2), change: null, activity },
    {
      position: position(3), change: {
        kind: "text", turnId: "active", itemId: "answer", delta: " de vérification", phase: "commentary"
      }
    },
    {
      position: position(4), change: null, activity: {
        ...activity, item: { ...activity.item, running: false }
      }
    }
  ];

  equal(applyReplay(transcript, events), "changed");
  const { subTurns } = buildChatTurnStructure(transcript.turns.get("active"));
  equal(subTurns[0].assistantAnswer, null);
  deepEqual(subTurns[0].reasoningItems.map(item => item.id), ["answer", "file"]);
  equal(subTurns[0].reasoningItems[0].content, "Début de vérification");
  equal(subTurns[0].reasoningItems[1].running, false);
});

test("completion with only status keeps text and clears running activities", () => {
  const command = { id: "command", role: "activity", kind: "commandExecution", content: "", running: true };
  const transcript = createTranscript({
    history: { turns: [], nextCursor: null },
    snapshot: {
      turn: { ...active, activities: [{ before: 1, item: command }] }, pendingApprovals: [], position: position(1)
    }
  });
  const change = { kind: "completed", turn: { id: "active", status: "completed", items: [] } };

  equal(applyReplay(transcript, [{ position: position(2), change }]), "changed");
  deepEqual(transcript.turns.get("active").items, [userItem, { ...command, running: false }, active.items[1]]);
  equal(transcript.activeTurnId, null);
});
