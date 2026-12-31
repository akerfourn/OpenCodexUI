import { runInAction } from "mobx";
import { describe, expect, it, vi } from "vitest";

import type {
  DaemonThreadLiveResume,
  DaemonThreadLiveUpdate,
  OpenCodexTurn
} from "@open-codex-ui/opencodex-protocol";

import { ChatStore } from "../../src/stores/chat/ChatStore";
import { createProjectStore, createRootStore, createThread, createTurn, flushPromises } from "./chatStoreFixtures";

describe("Rust chat stream", () => {
  it("installs the active reflection and ignores fragments represented by the opening", () => {
    const { chat, turn } = openChat();

    expect(chat.runtime.activeTurnId).toBe(turn.id);
    expect(chat.runtime.isWorking).toBe(true);
    expect(chat.timeline.turns[1]?.items[0]?.summary).toBe("J’examine le plan.");

    runInAction(() => {
      chat.liveStream.receive(delta(3, "Début"));
      chat.liveStream.receive(delta(4, " de réponse"));
      chat.liveStream.receive(delta(4, " de réponse"));
    });

    expect(answer(chat)).toBe("Début de réponse");
    chat.dispose();
  });

  it("replays missing fragments and buffers changes received during the replay request", async () => {
    const { root, chat } = openChat();
    let reply: (resume: DaemonThreadLiveResume) => void = () => undefined;
    vi.mocked(root.request).mockReturnValueOnce(new Promise<DaemonThreadLiveResume>((resolve) => {
      reply = resolve;
    }));
    runInAction(() => {
      chat.liveStream.receive(delta(5, " réponse"));
      chat.liveStream.receive(delta(6, "."));
    });
    expect(root.request).toHaveBeenCalledWith({
      type: "threads.resumeLive",
      sourceId: "source-1",
      threadId: "thread-1",
      after: { streamId: "stream", revision: 3 }
    });
    expect(answer(chat)).toBe("Début");

    reply({ kind: "replay", events: [delta(4, " de"), delta(5, " réponse")] });
    await flushPromises();

    expect(answer(chat)).toBe("Début de réponse.");
    expect(root.request).toHaveBeenCalledTimes(1);
    chat.dispose();
  });

  it("reconciles an optimistic prompt before the start request returns", () => {
    const { chat } = openChat();
    chat.runtime.applyRuntimeIdle(false);
    const attempt = chat.runtime.beginTurnStart(true, "Bonjour");
    const optimistic = chat.timeline.createOptimisticUserTurn("thread-1", "Bonjour", []);
    chat.runtime.setPendingTurnId(optimistic);
    const turn = createTurn("new-turn", "inProgress");
    turn.items = [{ id: "codex-user", role: "user", status: "completed", createdAt: null, content: "Bonjour" }];

    runInAction(() => chat.liveStream.receive({
      type: "thread.live.updated", sourceId: "source-1", threadId: "thread-1",
      position: { streamId: "stream", revision: 4 },
      change: { kind: "started", turn }
    }));

    expect(chat.runtime.isAwaitingTurnStartConfirmation).toBe(true);
    expect(chat.timeline.turns.some((entry) => entry.id === optimistic)).toBe(false);
    expect(chat.timeline.turns.at(-1)?.items).toEqual(turn.items);
    chat.confirmTurnStarted(attempt, turn.id);
    expect(chat.runtime.activeTurnId).toBe(turn.id);
    expect(chat.timeline.turns.at(-1)?.items).toEqual(turn.items);
    chat.dispose();
  });

  it("refreshes the history and installs a new cursor when the stream has expired", async () => {
    const { root, chat, turn } = openChat();
    const completed = { ...turn, status: "completed", items: [{
      ...turn.items[1]!, status: "completed" as const, content: "Réponse finale"
    }] };
    vi.mocked(root.request).mockResolvedValueOnce({
      kind: "snapshot",
      history: { turns: [completed], nextCursor: "older-page" },
      snapshot: { turn: null, pendingApprovals: [], position: { streamId: "fresh", revision: 10 } }
    } satisfies DaemonThreadLiveResume);

    runInAction(() => chat.liveStream.receive(delta(11, "obsolete")));
    await flushPromises();

    expect(answer(chat)).toBe("Réponse finale");
    expect(chat.runtime.isWorking).toBe(false);
    expect(chat.timeline.turns.map((entry) => entry.id)).toEqual(["older", turn.id]);
    vi.mocked(root.request).mockResolvedValueOnce({ turns: [], nextCursor: null });
    chat.timeline.loadOlderMessages();
    expect(root.request).toHaveBeenLastCalledWith({
      type: "threads.readPage", sourceId: "source-1", threadId: "thread-1", cursor: "older-page"
    });
    await flushPromises();
    chat.dispose();
  });
});

/** Provides one open, source-scoped conversation with an active Rust turn. */
function openChat(): { root: ReturnType<typeof createRootStore>; chat: ChatStore; turn: OpenCodexTurn } {
  const root = createRootStore();
  const project = createProjectStore();
  project.threadListStore.loadingThreadId = null;
  const chat = new ChatStore(createThread({}), project, root);
  const turn = createTurn("active", "inProgress");
  turn.items = [
    { id: "reasoning", role: "activity", kind: "reasoning", status: "streaming", createdAt: null,
      content: "J’examine le plan.", summary: "J’examine le plan." },
    { id: "assistant", role: "assistant", status: "streaming", createdAt: null, content: "Début" }
  ];
  chat.applyOpenedSnapshot([createTurn("older", "completed")], "thread.opened", true, false, {
    turn, pendingApprovals: [], position: { streamId: "stream", revision: 3 }
  });
  return { root, chat, turn };
}

/** Produces the same delta envelope on the live and replay interfaces. */
function delta(revision: number, content: string): DaemonThreadLiveUpdate {
  return {
    type: "thread.live.updated", sourceId: "source-1", threadId: "thread-1",
    position: { streamId: "stream", revision },
    change: { kind: "text", turnId: "active", itemId: "assistant", delta: content }
  };
}

/** Returns the text of the authoritative assistant item currently displayed. */
function answer(chat: ChatStore): string | undefined {
  return chat.timeline.turns.at(-1)?.items.find((item) => item.id === "assistant")?.content;
}
