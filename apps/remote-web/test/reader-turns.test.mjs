import { deepEqual, equal, match } from "node:assert/strict";
import { test } from "node:test";
import { JSDOM } from "jsdom";

import * as chatTurnStructure from "../../../packages/opencodex-ui/src/stores/chat/chatTurnStructure.mjs";
import { createTurnRenderer } from "../reader-turns.mjs";

test("turns render one accordion per steer and the final answer stays visible outside it", () => {
  const dom = new JSDOM("<main></main>");
  const previousDocument = globalThis.document;
  globalThis.document = dom.window.document;
  try {
    const container = document.querySelector("main");
    const renderer = createTurnRenderer(container, chatTurnStructure);
    const first = { id: "older", items: [{ id: "older-user", role: "user", content: "Message précédent" }] };
    const turn = {
      id: "current",
      durationMs: 12000,
      items: [
        { id: "prompt", role: "user", content: "Bonjour" },
        { id: "comment", role: "assistant", phase: "commentary", content: "Je vérifie." },
        { id: "command", role: "activity", kind: "commandExecution", content: "" },
        { id: "steer", role: "user", content: "Précision" },
        { id: "file", role: "activity", kind: "fileChange", content: "" },
        { id: "answer", role: "assistant", phase: "final_answer", content: "Résultat" }
      ]
    };
    renderer.render({ turns: new Map([[first.id, first], [turn.id, turn]]), activeTurnId: null });
    const [older, current] = container.children;
    deepEqual([...current.children].map(element => element.tagName), ["ARTICLE", "DETAILS", "ARTICLE", "DETAILS", "ARTICLE"]);
    equal(current.children[2].classList.contains("steer-message"), true);
    equal(current.lastElementChild.textContent, "Résultat");
    const [reflection, activity] = current.querySelectorAll("details");
    equal(reflection.open, false);
    match(reflection.querySelector("summary").textContent, /Réflexion et activités \(12 s\)/u);

    activity.open = true;
    activity.dispatchEvent(new dom.window.Event("toggle"));
    equal(activity.querySelector(".activity-label").textContent, "Modification de fichiers");
    activity.querySelector("summary").focus();
    const updated = { ...turn, durationMs: 13000 };
    renderer.render({ turns: new Map([[first.id, first], [updated.id, updated]]), activeTurnId: null });
    equal(container.firstElementChild, older);
    equal(container.querySelector("details[open] .activity-label").textContent, "Modification de fichiers");
    equal(document.activeElement, container.querySelector("details[open] summary"));
  } finally {
    globalThis.document = previousDocument;
    dom.window.close();
  }
});

test("the command action follows the daemon's permission without disclosing other activities", () => {
  const dom = new JSDOM("<main></main>");
  const previousDocument = globalThis.document;
  globalThis.document = dom.window.document;
  try {
    const calls = [];
    const container = document.querySelector("main");
    const renderer = createTurnRenderer(container, chatTurnStructure, (turnId, itemId) => calls.push([turnId, itemId]));
    const turn = { id: "turn", items: [
      { id: "command", role: "activity", kind: "commandExecution", content: "", running: true },
      { id: "change", role: "activity", kind: "fileChange", content: "" }
    ] };
    const transcript = { turns: new Map([[turn.id, turn]]), activeTurnId: turn.id };
    renderer.render(transcript);
    equal(container.querySelector(".command-details-button"), null);

    renderer.render(transcript, true);
    const buttons = container.querySelectorAll(".command-details-button");
    equal(buttons.length, 1);
    buttons[0].click();
    deepEqual(calls, [["turn", "command"]]);

    renderer.render(transcript, false);
    equal(container.querySelector(".command-details-button"), null);
  } finally {
    globalThis.document = previousDocument;
    dom.window.close();
  }
});
