import type { OpenCodexApproval, OpenCodexThread, OpenCodexTurn } from "./messages/threads.js";

/** Capabilities advertised by the running backend when the application opens. */
export interface OpenCodexBackendCapabilities {
  paginatedThreadHistory: boolean;
  activeTurnSnapshot: boolean;
}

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
}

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
