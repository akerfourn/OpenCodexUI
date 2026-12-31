import { runInAction } from "mobx";

import type {
  DaemonThreadActiveTurnSnapshot,
  DaemonThreadLivePosition,
  DaemonThreadLiveResume,
  DaemonThreadLiveUpdate,
  OpenCodexTurn,
  OpenCodexTurnItem
} from "@open-codex-ui/opencodex-protocol";

import type { RootStore } from "../RootStore";
import type { ChatStore } from "./ChatStore";
import { mergeLiveTurn } from "./chatTurnMutations";
import { isRunningTurnStatus } from "./chatTurnUtils";

const MAX_PENDING_UPDATES = 128;

/** Reconciles an opened chat with the daemon's ordered stream. */
export class ChatLiveStreamStore {
  private position: DaemonThreadLivePosition | undefined;
  private pending: DaemonThreadLiveUpdate[] = [];
  private recovering = false;
  private opening = 0;

  constructor(private readonly chat: ChatStore, private readonly root: RootStore) {}

  /** Indicates that this timeline has a baseline from the ordered stream. */
  get isFollowing(): boolean {
    return this.position !== undefined;
  }

  /** Installs the baseline published at the same time as the opening event. */
  open(snapshot: DaemonThreadActiveTurnSnapshot): void {
    this.reset();
    this.install(snapshot);
  }

  /** Invalidates pending reads when a timeline is cleared or disposed. */
  reset(): void {
    this.opening += 1;
    this.position = undefined;
    this.pending = [];
    this.recovering = false;
  }

  /** Applies a change only after all preceding changes have been applied. */
  receive(event: DaemonThreadLiveUpdate): void {
    const position = this.position;
    if (position === undefined || event.threadId !== this.chat.codexThreadId
      || event.sourceId !== this.chat.sourceId) {
      return;
    }

    if (event.position.streamId === position.streamId
      && event.position.revision <= position.revision) {
      return;
    }

    if (this.recovering) {
      if (this.pending.length === MAX_PENDING_UPDATES) this.pending.shift();
      this.pending.push(event);
      return;
    }

    if (event.position.streamId !== position.streamId
      || event.position.revision !== position.revision + 1) {
      this.resume();
      return;
    }

    this.apply(event);
  }

  /** Requests a contiguous replay or an authoritative page after losing the stream. */
  resume(): void {
    const after = this.position;
    const { sourceId, codexThreadId } = this.chat;
    if (this.recovering || after === undefined || sourceId === null || codexThreadId === null) {
      return;
    }

    this.recovering = true;
    const opening = this.opening;
    void this.root.request<DaemonThreadLiveResume>({
      type: "threads.resumeLive",
      sourceId,
      threadId: codexThreadId,
      after: { ...after }
    }).then((reply) => runInAction(() => {
      if (opening !== this.opening) return;
      if (this.chat.codexThreadId !== codexThreadId || this.chat.sourceId !== sourceId) {
        this.reset();
        return;
      }

      const received = this.pending;
      this.pending = [];
      this.recovering = false;
      if (reply.kind === "snapshot") {
        this.restore(reply.history.turns, reply.snapshot, reply.history.nextCursor);
      } else {
        for (const event of reply.events) this.receive(event);
      }

      for (const event of received) this.receive(event);
    })).catch(() => {
      if (opening === this.opening) {
        this.recovering = false;
        this.pending = [];
      }
    });
  }

  /** Applies the live revision and reinstates the approval state of this conversation. */
  private install(snapshot: DaemonThreadActiveTurnSnapshot): void {
    this.position = snapshot.position;
    this.chat.liveEvents.discardBufferedContent();
    this.chat.approvals = snapshot.pendingApprovals;
  }

  /** Refreshes a disconnected timeline while retaining the pages it already loaded. */
  private restore(
    history: OpenCodexTurn[],
    snapshot: DaemonThreadActiveTurnSnapshot,
    cursor: string | null
  ): void {
    const turns = withLiveTurns(history, snapshot);
    const first = turns[0];
    if (snapshot.position?.streamId !== this.position?.streamId || first === undefined
      || !this.chat.timeline.turns.some((turn) => turn.id === first.id)) {
      this.chat.timeline.useHistoryCursor(cursor);
    }
    this.install(snapshot);
    this.chat.timeline.mergeLivePage(turns);

    if (snapshot.turn !== null) {
      this.chat.applyTurnStarted(snapshot.turn.id);
      return;
    }

    if (snapshot.recentCompletedTurn !== undefined) {
      this.complete(snapshot.recentCompletedTurn);
    }
    if (this.chat.runtime.activeTurnId !== null && !this.chat.runtime.isAwaitingTurnStartConfirmation) {
      this.chat.runtime.applyRuntimeIdle(this.chat.runtime.hasUnseenCompletedTurn);
    }
  }

  /** Applies a canonical change and advances the acknowledged position. */
  private apply(event: DaemonThreadLiveUpdate): void {
    this.applyChange(event.change);
    this.position = event.position;
  }

  /** Applies a change to the same timeline and runtime used by the desktop chat. */
  private applyChange(change: DaemonThreadLiveUpdate["change"]): void {
    switch (change.kind) {
      case "started":
        this.chat.applyTurnStarted(change.turn.id);
        this.chat.timeline.updateLiveTurn(change.turn);
        this.reconcilePendingPrompt(change.turn.id);
        return;
      case "completed":
        this.chat.timeline.updateLiveTurn(change.turn);
        this.complete(change.turn);
        return;
      case "item":
        this.applyItem(change.turnId, change.item);
        if (change.item.role === "user") this.reconcilePendingPrompt(change.turnId);
        return;
      case "text":
        this.chat.timeline.appendAssistantDelta(
          change.turnId, change.itemId, change.delta, change.phase ?? null
        );
        return;
      case "approval":
        this.chat.addApproval(change.approval);
        return;
      case "approvalResolved":
        this.chat.removeApproval(change.approvalId);
        return;
      case "closed":
        this.chat.runtime.applyRuntimeIdle(false);
    }
  }

  /** Reuses the existing completion behavior and associated Git refresh. */
  private complete(turn: OpenCodexTurn): void {
    const shouldRefreshGit = this.chat.runtime.activeTurnId === turn.id;
    this.chat.applyTurnCompleted(
      turn.id, turn.durationMs, turn.status ?? undefined, turn.errorMessage ?? undefined
    );
    if (shouldRefreshGit) {
      const project = this.root.projectsStore.findProjectStoreForThread(turn.threadId, this.chat.sourceId);
      void project?.gitStore.statusStore.refresh();
    }
  }

  /** Replaces items by identity and reconciles one matching optimistic input. */
  private applyItem(turnId: string, item: OpenCodexTurnItem): void {
    const turn = this.chat.timeline.findOrCreateTurn(turnId);
    const index = turn.items.findIndex((entry) => entry.id === item.id);
    if (index >= 0) {
      turn.items.splice(index, 1, item);
    } else {
      const optimistic = turn.items.findIndex((entry) => matchesOptimisticInput(turnId, entry, item));
      if (optimistic >= 0) turn.items.splice(optimistic, 1);
      turn.items.push(item);
    }
    this.chat.timeline.refreshTurnStructure(turnId);
  }

  /** Joins a local pending prompt to the confirmed turn without ending its request attempt. */
  private reconcilePendingPrompt(turnId: string): void {
    const pendingId = this.chat.runtime.pendingTurnId;
    if (pendingId === null || pendingId === turnId) return;

    const { turns } = this.chat.timeline;
    const pending = turns.find((turn) => turn.id === pendingId);
    const prompt = pending?.items.find((item) => item.role === "user");
    const confirmed = turns.find((turn) => turn.id === turnId)?.items.find((item) => (
      item.role === "user" && item.kind !== "steer"
    ));
    if (prompt === undefined || confirmed === undefined || !matchesOptimisticInput(turnId, prompt, confirmed)) {
      return;
    }

    const nextPending = this.chat.timeline.movePendingTurnToStartedTurn(turnId, pendingId);
    this.chat.runtime.setPendingTurnId(nextPending);
  }
}

/** Combines a historical page with live and just-completed turns at its publication point. */
export function withLiveTurns(
  history: OpenCodexTurn[],
  snapshot: DaemonThreadActiveTurnSnapshot
): OpenCodexTurn[] {
  const turns = [...history];
  const current = [snapshot.recentCompletedTurn, snapshot.turn];
  for (const turn of current) {
    if (turn === undefined || turn === null) continue;

    const index = turns.findIndex((entry) => entry.id === turn.id);
    const existing = turns[index];
    if (existing === undefined) {
      const activeIndex = turns.findIndex((entry) => entry.id === snapshot.turn?.id);
      if (activeIndex === -1) {
        turns.push(turn);
      } else {
        turns.splice(activeIndex, 0, turn);
      }
    } else if (turn === snapshot.turn || isRunningTurnStatus(existing.status)
      || existing.items.length === 0) {
      turns[index] = mergeLiveTurn(existing, turn);
    }
  }
  return turns;
}

/** Pairs locally generated user items without collapsing distinct confirmed messages. */
function matchesOptimisticInput(
  turnId: string,
  optimistic: OpenCodexTurnItem,
  confirmed: OpenCodexTurnItem
): boolean {
  return optimistic.role === "user" && confirmed.role === "user"
    && (optimistic.id.startsWith("pending:") || optimistic.id.startsWith(`${turnId}:steer:`))
    && optimistic.content === confirmed.content
    && (optimistic.attachments?.length ?? 0) === (confirmed.attachments?.length ?? 0)
    && (optimistic.attachments?.every((attachment, index) => {
      const counterpart = confirmed.attachments?.[index];
      return counterpart?.kind === attachment.kind && counterpart.value === attachment.value;
    }) ?? true);
}
