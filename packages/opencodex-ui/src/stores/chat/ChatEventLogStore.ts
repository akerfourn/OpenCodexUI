/**
 * Holds the live metadata-only Codex event trace and its turn error summaries.
 */
import { action, makeAutoObservable, observable, runInAction, type IObservableArray } from "mobx";

import type {
  OpenCodexEvent,
  OpenCodexThreadEventLogEntry,
  OpenCodexThreadEventLogPage
} from "@open-codex-ui/opencodex-protocol";

import type { RootChildStore } from "../RootChildStore";
import type { RootStore } from "../RootStore";

const EVENT_LOG_LIMIT = 500;

/** Lets failed turns observe errors from their own thread's event log. */
export type ThreadTurnErrorLog = {
  watch(): () => void;
  readMessages(turnId: string): readonly string[];
};

type TurnErrorEntry = OpenCodexThreadEventLogEntry & {
  turnId: string;
  details: { errorMessage: string };
};

type WatchedTurnErrors = {
  readers: number;
  entries: IObservableArray<TurnErrorEntry>;
};

/**
 * Stores the selected chat trace and shares error lookups between failed turns.
 */
export class ChatEventLogStore implements RootChildStore {
  /** Entries currently displayed by the event log dialog. */
  entries: OpenCodexThreadEventLogEntry[] = [];
  /** Thread currently displayed by the dialog. */
  activeThreadId: string | null = null;
  /** Source currently displayed by the dialog. */
  activeSourceId: string | null = null;
  /** Whether the initial or manual read is in progress. */
  isLoading = false;
  /** Last read error, when any. */
  error: string | null = null;
  /** Whether older entries were evicted from the backend ring buffer. */
  truncated = false;
  /** Error summaries shared by failed rows viewing the same source and thread. */
  private readonly watchedTurnErrors = observable.map<string, WatchedTurnErrors>(
    undefined, { deep: false }
  );

  /**
   * Creates the chat event log store.
   *
   * @param root Root store used for backend requests.
   */
  constructor(private readonly root: RootStore) {
    makeAutoObservable<ChatEventLogStore, "root" | "watchedTurnErrors">(this, {
      root: false,
      watchedTurnErrors: false
    });
  }

  /** Creates a source-aware reader that loads the log when a failed row mounts. */
  turnErrorsForThread(threadId: string, sourceId: string | null): ThreadTurnErrorLog {
    const key = createThreadKey(threadId, sourceId);
    return {
      watch: () => this.watchTurnErrors(key, threadId, sourceId),
      readMessages: (turnId) => this.watchedTurnErrors.get(key)?.entries
        .filter((entry) => entry.turnId === turnId)
        .map((entry) => entry.details.errorMessage) ?? []
    };
  }

  /**
   * Applies one backend event.
   *
   * @param event Backend event.
   * @returns Nothing.
   */
  handleEvent(event: OpenCodexEvent): void {
    if (event.type !== "thread.eventLog.updated") {
      return;
    }

    const { entry } = event;
    if (this.isActiveThread(event.threadId, event.sourceId)) {
      this.entries = mergeEntries(this.entries, [entry]);
    }

    if (isTurnErrorEntry(entry)) {
      const watch = this.watchedTurnErrors.get(createThreadKey(entry.threadId, entry.sourceId));
      if (watch !== undefined) {
        watch.entries.replace(mergeEntries(watch.entries, [entry]).slice(-EVENT_LOG_LIMIT));
      }
    }
  }

  /**
   * Opens a trace and loads its current entries.
   *
   * @param threadId Thread identifier.
   * @param sourceId Source identifier, or `null` for an orphaned thread.
   */
  open(threadId: string, sourceId: string | null): void {
    this.activeThreadId = threadId;
    this.activeSourceId = sourceId;
    this.entries = [];
    this.error = null;
    this.truncated = false;
    void this.load(threadId, sourceId);
  }

  /**
   * Closes the current trace.
   */
  close(): void {
    this.activeThreadId = null;
    this.activeSourceId = null;
    this.entries = [];
    this.error = null;
    this.truncated = false;
    this.isLoading = false;
  }

  /**
   * Reloads the currently selected trace.
   *
   * @returns Promise resolved after the read completes.
   */
  async refresh(): Promise<void> {
    if (this.activeThreadId === null) {
      return;
    }

    await this.load(this.activeThreadId, this.activeSourceId);
  }

  /**
   * Reads one bounded trace page from the backend.
   *
   * @param threadId Thread identifier.
   * @param sourceId Source identifier.
   * @returns Promise resolved after the read completes.
   */
  private async load(threadId: string, sourceId: string | null): Promise<void> {
    this.isLoading = true;

    try {
      const page = await this.readPage(threadId, sourceId);

      runInAction(() => {
        if (!this.isActiveThread(threadId, sourceId)) {
          return;
        }

        this.entries = mergeEntries(this.entries, page.entries);
        this.truncated = page.truncated;
        this.isLoading = false;
        this.error = null;
      });
    } catch (error) {
      runInAction(() => {
        if (!this.isActiveThread(threadId, sourceId)) {
          return;
        }

        this.isLoading = false;
        this.error = error instanceof Error ? error.message : String(error);
      });
    }
  }

  /** Loads one page for all mounted error rows and releases it after the last row leaves. */
  private watchTurnErrors(key: string, threadId: string, sourceId: string | null): () => void {
    const existing = this.watchedTurnErrors.get(key);
    const watch = existing ?? { readers: 0, entries: observable.array<TurnErrorEntry>([], { deep: false }) };
    watch.readers += 1;
    if (existing === undefined) {
      this.watchedTurnErrors.set(key, watch);
      void this.loadTurnErrors(threadId, sourceId, watch);
    }

    return action(() => {
      watch.readers -= 1;
      if (watch.readers === 0) {
        this.watchedTurnErrors.delete(key);
      }
    });
  }

  /** Reads retained errors and reconciles updates received while the page was loading. */
  private async loadTurnErrors(
    threadId: string,
    sourceId: string | null,
    watch: WatchedTurnErrors
  ): Promise<void> {
    // The request boundary reports read failures. The turn still supplies its final error.
    const page = await this.readPage(threadId, sourceId).catch(() => null);
    if (page === null || this.watchedTurnErrors.get(createThreadKey(threadId, sourceId)) !== watch) {
      return;
    }

    const entries = page.entries.filter(isTurnErrorEntry)
      .filter((entry) => entry.threadId === threadId && entry.sourceId === sourceId);
    runInAction(() => {
      watch.entries.replace(mergeEntries(entries, watch.entries).slice(-EVENT_LOG_LIMIT));
    });
  }

  /** Requests the bounded thread journal for the supplied source and thread. */
  private readPage(threadId: string, sourceId: string | null): Promise<OpenCodexThreadEventLogPage> {
    return this.root.request<OpenCodexThreadEventLogPage>({
      type: "threads.eventLog.read",
      threadId,
      sourceId,
      limit: EVENT_LOG_LIMIT
    });
  }

  /**
   * Checks whether an event belongs to the currently displayed source/thread.
   *
   * @param threadId Thread identifier.
   * @param sourceId Source identifier.
   * @returns Whether the dialog owns the event.
   */
  private isActiveThread(threadId: string, sourceId?: string | null): boolean {
    return this.activeThreadId === threadId &&
      this.activeSourceId === (sourceId ?? null);
  }
}

/** Keys an error watch by exact source and thread, including orphaned threads. */
function createThreadKey(threadId: string, sourceId: string | null): string {
  return JSON.stringify([sourceId, threadId]);
}

/** Identifies notification errors that the backend could associate with a turn. */
function isTurnErrorEntry(entry: OpenCodexThreadEventLogEntry): entry is TurnErrorEntry {
  return entry.turnId !== null &&
    (entry.eventName === "error" || entry.eventName === "turn/completed") &&
    typeof entry.details.errorMessage === "string" &&
    entry.details.errorMessage.trim().length > 0;
}

/** Upserts trace entries by identity and preserves their chronological order. */
function mergeEntries<Entry extends OpenCodexThreadEventLogEntry>(
  entries: readonly Entry[],
  updates: readonly Entry[]
): Entry[] {
  const entriesById = new Map(entries.map((entry) => [entry.id, entry]));
  for (const entry of updates) {
    entriesById.set(entry.id, entry);
  }

  return Array.from(entriesById.values()).sort((left, right) => left.sequence - right.sequence);
}
