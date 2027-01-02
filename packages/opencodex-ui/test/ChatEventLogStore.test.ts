import type {
  OpenCodexEvent,
  OpenCodexThreadEventLogEntry,
  OpenCodexThreadEventLogPage
} from "@open-codex-ui/opencodex-protocol";
import { describe, expect, it, vi } from "vitest";

import { ChatEventLogStore } from "../src/stores/chat/ChatEventLogStore";
import type { RootStore } from "../src/stores/RootStore";
import { createDeferred } from "./ProjectGitReferencesStore.fixture";

describe("ChatEventLogStore", () => {
  it("should share a source-aware journal read between failed rows", async () => {
    const request = vi.fn().mockResolvedValue({
      entries: [
        createEntry(1, "The connection dropped."),
        createEntry(2, "Another turn failed.", { turnId: "turn-2" }),
        createEntry(3, "Another source failed.", { sourceId: "source-2" }),
        createEntry(4, "Another thread failed.", { threadId: "thread-2" }),
        createEntry(5, "Content-free metadata.", { eventName: "item/completed" }),
        createEntry(6, "No turn assigned.", { turnId: null })
      ],
      truncated: false
    });
    const store = new ChatEventLogStore({ request } as unknown as RootStore);
    const errorLog = store.turnErrorsForThread("thread-1", "source-1");

    const releaseFirstRow = errorLog.watch();
    const releaseSecondRow = errorLog.watch();
    await vi.waitFor(() => expect(errorLog.readMessages("turn-1")).toEqual(["The connection dropped."]));

    expect(request).toHaveBeenCalledTimes(1);
    expect(request).toHaveBeenCalledWith({
      type: "threads.eventLog.read",
      threadId: "thread-1",
      sourceId: "source-1",
      limit: 500
    });
    expect(errorLog.readMessages("turn-2")).toEqual(["Another turn failed."]);
    expect(store.activeThreadId).toBeNull();
    releaseFirstRow();
    expect(errorLog.readMessages("turn-1")).toEqual(["The connection dropped."]);
    releaseSecondRow();
    expect(errorLog.readMessages("turn-1")).toEqual([]);
  });

  it("should preserve newer errors received during a journal read", async () => {
    const page = createDeferred<OpenCodexThreadEventLogPage>();
    const request = vi.fn().mockReturnValue(page.promise);
    const store = new ChatEventLogStore({ request } as unknown as RootStore);
    const errorLog = store.turnErrorsForThread("thread-1", "source-1");
    const release = errorLog.watch();

    const completed = createEntry(2, "The last retry failed.", { eventName: "turn/completed" });
    const otherSource = createEntry(3, "Wrong source.", { sourceId: "source-2" });
    store.handleEvent(createUpdate(completed));
    store.handleEvent(createUpdate(otherSource));
    expect(errorLog.readMessages("turn-1")).toEqual(["The last retry failed."]);

    page.resolve({ entries: [createEntry(1, "The request timed out.")], truncated: false });
    await vi.waitFor(() => expect(errorLog.readMessages("turn-1")).toEqual([
      "The request timed out.", "The last retry failed."
    ]));
    release();
  });
});

/** Builds one received error with the requested conversation and turn ownership. */
function createEntry(
  sequence: number,
  message: string,
  overrides: Partial<OpenCodexThreadEventLogEntry> = {}
): OpenCodexThreadEventLogEntry {
  return {
    id: `entry-${sequence}`,
    sequence,
    stage: "received",
    eventName: "error",
    sourceId: "source-1",
    threadId: "thread-1",
    turnId: "turn-1",
    itemId: null,
    occurredAt: "2027-01-02T00:00:00.000Z",
    lastOccurredAt: "2027-01-02T00:00:00.000Z",
    count: 1,
    details: { errorMessage: message },
    ...overrides
  };
}

/** Publishes a live entry using the same scope as its journal record. */
function createUpdate(entry: OpenCodexThreadEventLogEntry): OpenCodexEvent {
  return {
    type: "thread.eventLog.updated",
    sourceId: entry.sourceId,
    threadId: entry.threadId,
    entry
  };
}
