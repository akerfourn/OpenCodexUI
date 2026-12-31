import type {
  OpenCodexApproval, OpenCodexThread, OpenCodexTurn, OpenCodexTurnItem
} from "./messages/threads.js";

/** Capabilities advertised by the running backend when the application opens. */
export interface OpenCodexBackendCapabilities {
  paginatedThreadHistory: boolean;
  activeTurnSnapshot: boolean;
  liveThreadReplay?: boolean;
  idempotentTurnSends?: boolean;
  remotePairing?: boolean;
}

/** The original turn acknowledgement or a send awaiting confirmation from Codex. */
export type DaemonTurnSendResult =
  | { threadId: string; turnId: string }
  | { status: "unconfirmed"; threadId: string | null };

/** Reads the live state of one chat without opening it in another client. */
export interface DaemonThreadReadActiveTurnRequest {
  type: "threads.readActiveTurn";
  sourceId: string | null;
  threadId: string;
}

/** The current turn and its pending approvals at the time the daemon read them. */
export interface DaemonThreadActiveTurnSnapshot {
  turn: OpenCodexTurn | null;
  pendingApprovals: OpenCodexApproval[];
  /** Latest change included in the projection, when the chat has a live source. */
  position?: DaemonThreadLivePosition;
  /** Covers a completion that raced with the historical page read. */
  recentCompletedTurn?: OpenCodexTurn;
}

/** Revisions are ordered within one lifetime of a conversation stream. */
export interface DaemonThreadLivePosition {
  streamId: string;
  revision: number;
}

/** Compact changes to the daemon-owned view of a conversation. */
export type DaemonThreadLiveChange =
  | { kind: "started" | "completed"; turn: OpenCodexTurn }
  | { kind: "item"; turnId: string; item: OpenCodexTurnItem }
  | { kind: "text"; turnId: string; itemId: string; delta: string; phase?: OpenCodexTurnItem["phase"] }
  | { kind: "approval"; approval: OpenCodexApproval }
  | { kind: "approvalResolved"; approvalId: string }
  | { kind: "closed" };

/** One ordered change delivered through either the live transport or replay. */
export interface DaemonThreadLiveUpdate {
  type: "thread.live.updated";
  sourceId: string;
  threadId: string;
  position: DaemonThreadLivePosition;
  change: DaemonThreadLiveChange;
}

/** Requests the updates following an already applied conversation revision. */
export interface DaemonThreadResumeLiveRequest {
  type: "threads.resumeLive";
  sourceId: string;
  threadId: string;
  after: DaemonThreadLivePosition;
}

/** A contiguous replay or a fresh page and active snapshot when replay expired. */
export type DaemonThreadLiveResume =
  | { kind: "replay"; events: DaemonThreadLiveUpdate[] }
  | { kind: "snapshot"; history: DaemonThreadHistoryPage; snapshot: DaemonThreadActiveTurnSnapshot };

/** Reads the latest or a preceding history page through the Rust application backend. */
export interface DaemonThreadReadPageRequest {
  type: "threads.readPage";
  sourceId: string | null;
  threadId: string;
  /** Omit or pass null to read the latest page. */
  cursor?: string | null;
}

/** Chronological turns and the continuation for the next older page, if there is one. */
export interface DaemonThreadHistoryPage {
  turns: OpenCodexTurn[];
  /** Opaque continuation scoped to the daemon session, source and conversation. */
  nextCursor: string | null;
}

/** Source filters supported by the local conversation catalog. */
export type OpenCodexThreadSourceKind =
  | "cli" | "vscode" | "exec" | "appServer" | "subAgent" | "subAgentReview"
  | "subAgentCompact" | "subAgentThreadSpawn" | "subAgentOther" | "unknown";

/** One page from the source bound to the daemon session. */
export interface DaemonThreadListInput {
  cursor?: string | null;
  pageSize?: number | null;
  sortBy?: "createdAt" | "updatedAt" | null;
  sortDirection?: "asc" | "desc" | null;
  workingDirectories?: string[] | null;
  sourceKinds?: OpenCodexThreadSourceKind[] | null;
  searchTerm?: string | null;
  archived?: boolean | null;
  parentThreadId?: string | null;
  ancestorThreadId?: string | null;
}

/** Source metadata before display formatting and project or cache enrichment. */
export type SourceThreadSummary = Pick<OpenCodexThread,
  "id" | "sessionId" | "parentThreadId" | "codexTitle" | "preview" | "projectPath"
  | "branchName" | "threadSource" | "agentNickname" | "agentRole" | "subAgentSource"
  | "canAcceptDirectInput"
> & { updatedAtUnixSeconds: number | null; status: string | null };

/** Both cursors are opaque and scoped to the source and query. */
export interface DaemonThreadListPage {
  threads: SourceThreadSummary[];
  nextCursor: string | null;
  backwardsCursor: string | null;
}
