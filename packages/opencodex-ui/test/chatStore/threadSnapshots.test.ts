/** Covers thread snapshot replacement and timeline positioning. */
import { describe, expect, it } from "vitest";
import type { OpenCodexTurnItem } from "@open-codex-ui/opencodex-protocol";

import { createChatStore, createTurn } from "./chatStoreFixtures";

describe("ChatStore thread snapshots", () => {
  it("should preserve the scroll request state when refreshing an existing thread", () => {
    const chatStore = createChatStore({});
    const existingTurn = createTurn("turn-existing", "completed");

    chatStore.timeline.setTurns([existingTurn]);
    chatStore.applyOpenedSnapshot([existingTurn], "thread.opened", false, true);

    expect(chatStore.timeline.scrollToBottomVersion).toBe(0);
  });

  it("should request the bottom scroll when opening a new thread snapshot", () => {
    const chatStore = createChatStore({});

    chatStore.applyOpenedSnapshot(
      [createTurn("turn-new", "completed")],
      "thread.opened",
      false,
      false
    );

    expect(chatStore.timeline.scrollToBottomVersion).toBe(1);
  });

  it("should keep the first prompt when history is empty just after the turn completes", () => {
    const chatStore = createChatStore({});
    const attemptId = chatStore.runtime.beginTurnStart(true, "First prompt")!;
    const pendingId = chatStore.timeline.createOptimisticUserTurn("thread-1", "First prompt", []);
    chatStore.runtime.setPendingTurnId(pendingId);
    chatStore.confirmTurnStarted(attemptId, "turn-first");
    chatStore.applyTurnCompleted("turn-first", null, "completed");

    chatStore.applyOpenedSnapshot([], "thread.opened", false, true);

    expect(chatStore.timeline.turns[0]).toMatchObject({
      id: "turn-first",
      items: [{ role: "user", content: "First prompt" }]
    });

    const sourceTurn = createTurn("turn-first", "completed");
    sourceTurn.items = [firstPrompt];
    chatStore.applyOpenedSnapshot([sourceTurn], "thread.opened", false, true);

    expect(chatStore.timeline.turns[0]?.items).toEqual([firstPrompt]);
    chatStore.dispose();
  });

  it("should keep the first prompt ahead of activity in a partial turn snapshot", () => {
    const chatStore = createChatStore({});
    const pendingId = chatStore.timeline.createOptimisticUserTurn("thread-1", "First prompt", []);
    chatStore.runtime.setPendingTurnId(pendingId);
    chatStore.applyTurnStarted("turn-first");
    const partialTurn = createTurn("turn-first", "inProgress");
    partialTurn.items = [{
      id: "reasoning", role: "activity", content: "Thinking", status: "streaming", createdAt: null
    }];

    chatStore.timeline.applyTurnsSynced([partialTurn], false);

    expect(chatStore.timeline.turns[0]?.items.map((item) => item.content)).toEqual([
      "First prompt", "Thinking"
    ]);
    chatStore.dispose();
  });

  it("should keep one copy of the first prompt when history arrives before start confirmation", () => {
    const chatStore = createChatStore({});
    const attemptId = chatStore.runtime.beginTurnStart(true, "First prompt")!;
    const pendingId = chatStore.timeline.createOptimisticUserTurn("thread-1", "First prompt", []);
    chatStore.runtime.setPendingTurnId(pendingId);
    const sourceTurn = createTurn("turn-first", "inProgress");
    sourceTurn.items = [firstPrompt];
    chatStore.applyOpenedSnapshot([sourceTurn], "thread.opened", false, true);

    chatStore.confirmTurnStarted(attemptId, sourceTurn.id);

    expect(chatStore.timeline.turns.map((turn) => turn.id)).toEqual([sourceTurn.id]);
    expect(chatStore.timeline.turns[0]?.items).toEqual([firstPrompt]);
    chatStore.dispose();
  });
});

const firstPrompt: OpenCodexTurnItem = {
  id: "codex-user", role: "user", content: "First prompt", status: "completed", createdAt: null
};
