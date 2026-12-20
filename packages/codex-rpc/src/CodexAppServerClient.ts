/**
 * Provides typed JSON-RPC methods for the local `codex app-server` process.
 */
import { CodexAppServerTransport } from "./CodexAppServerTransport";
import { CodexClientActivity } from "./CodexClientActivity";
import { resolveProcessRequest } from "./processRequest";
import { CodexProcessError, JsonRpcError } from "./types";
import type {
  CodexAppServerClientOptions,
  CodexClientActivitySnapshot,
  CodexNotification,
  CodexServerRequest,
  Disposable,
  JsonRpcId
} from "./types";

import type { ThreadListParams } from "./generated/v2/ThreadListParams";
import type { ThreadListResponse } from "./generated/v2/ThreadListResponse";
import type { ThreadArchiveResponse } from "./generated/v2/ThreadArchiveResponse";
import type { ThreadDeleteResponse } from "./generated/v2/ThreadDeleteResponse";
import type { ThreadReadResponse } from "./generated/v2/ThreadReadResponse";
import type { ThreadResumeParams } from "./generated/v2/ThreadResumeParams";
import type { ThreadResumeResponse } from "./generated/v2/ThreadResumeResponse";
import type { ThreadForkParams } from "./generated/v2/ThreadForkParams";
import type { ThreadForkResponse } from "./generated/v2/ThreadForkResponse";
import type { ThreadRevertParams } from "./generated/v2/ThreadRevertParams";
import type { ThreadRevertResponse } from "./generated/v2/ThreadRevertResponse";
import type { ThreadRollbackParams } from "./generated/v2/ThreadRollbackParams";
import type { ThreadRollbackResponse } from "./generated/v2/ThreadRollbackResponse";
import type { ThreadCompactStartResponse } from "./generated/v2/ThreadCompactStartResponse";
import type { ThreadSetNameResponse } from "./generated/v2/ThreadSetNameResponse";
import type { ThreadGoalClearResponse } from "./generated/v2/ThreadGoalClearResponse";
import type { ThreadGoalGetResponse } from "./generated/v2/ThreadGoalGetResponse";
import type { ThreadGoalSetParams } from "./generated/v2/ThreadGoalSetParams";
import type { ThreadGoalSetResponse } from "./generated/v2/ThreadGoalSetResponse";
import type { ThreadStartParams } from "./generated/v2/ThreadStartParams";
import type { ThreadStartResponse } from "./generated/v2/ThreadStartResponse";
import type { ThreadUnarchiveResponse } from "./generated/v2/ThreadUnarchiveResponse";
import type { ThreadUnsubscribeResponse } from "./generated/v2/ThreadUnsubscribeResponse";
import type { ThreadItemsListParams } from "./generated/v2/ThreadItemsListParams";
import type { ThreadItemsListResponse } from "./generated/v2/ThreadItemsListResponse";
import type { ThreadTurnsListParams } from "./generated/v2/ThreadTurnsListParams";
import type { ThreadTurnsListResponse } from "./generated/v2/ThreadTurnsListResponse";
import type { FsCreateDirectoryResponse } from "./generated/v2/FsCreateDirectoryResponse";
import type { FsGetMetadataResponse } from "./generated/v2/FsGetMetadataResponse";
import type { FsReadFileResponse } from "./generated/v2/FsReadFileResponse";
import type { FsWriteFileResponse } from "./generated/v2/FsWriteFileResponse";
import type { ReviewStartResponse } from "./generated/v2/ReviewStartResponse";
import type { TurnInterruptResponse } from "./generated/v2/TurnInterruptResponse";
import type { TurnStartParams } from "./generated/v2/TurnStartParams";
import type { TurnStartResponse } from "./generated/v2/TurnStartResponse";
import type { TurnSteerParams } from "./generated/v2/TurnSteerParams";
import type { TurnSteerResponse } from "./generated/v2/TurnSteerResponse";

/**
 * Manages the lifecycle of the Codex app-server process and the JSON-RPC messages exchanged with it.
 */
export class CodexAppServerClient {
  private readonly transport: CodexAppServerTransport;
  /** Pending requests and long-running work owned by this connection. */
  private readonly activity: CodexClientActivity;
  /** Source-owned resolver; remote commands must never be resolved on the local host. */
  private readonly resolveProcessExecutable: CodexAppServerClientOptions["resolveProcessExecutable"];
  /** Retired source clients cannot silently restart through a retained reference. */
  private disposed = false;

  /**
   * Creates a client with optional command, timeout, and process overrides.
   *
   * @param options Runtime options for launching and observing the Codex app-server.
   */
  constructor(options: CodexAppServerClientOptions = {}) {
    this.transport = new CodexAppServerTransport(options);
    this.resolveProcessExecutable = options.resolveProcessExecutable;
    this.activity = new CodexClientActivity(options.onActivityChange, options.onActivityDetailsChange);
    this.transport.onServerRequest(request => this.activity.requestApproval(request.id));
    this.transport.onNotification(notification => this.activity.notification(notification));
    this.transport.onClose(() => this.activity.clear());
  }

  /** Returns the source-native storage root, never a path inferred from the UI host. */
  async getCodexHome(): Promise<string> {
    this.requireAvailable();
    return await this.transport.getCodexHome();
  }

  /** Whether this source uses the daemon's versioned session protocol. */
  get usesDaemonSession(): boolean {
    return this.transport.opensDaemonSession;
  }

  /**
   * Starts the Codex app-server process and runs the JSON-RPC initialization handshake.
   *
   * @returns Promise resolved once the client is ready to send requests.
   */
  async start(): Promise<void> {
    this.requireAvailable();
    return this.transport.start();
  }

  /**
   * Stops the Codex app-server process and rejects outstanding requests.
   *
   * @returns Promise resolved once local process state has been cleared.
   */
  async stop(): Promise<void> {
    await this.transport.stop();
    this.activity.clear();
  }

  /** Whether stopping could interrupt work; passive metadata polling does not require confirmation. */
  get isBusy(): boolean { return this.activity.active; }

  /** Returns fresh content-free activity reasons for source lifecycle diagnostics. */
  get activityDetails(): CodexClientActivitySnapshot {
    return this.activity.snapshot;
  }

  /** Permanently retires this source connection and waits for its owned process to exit. */
  async dispose(): Promise<void> {
    this.disposed = true;
    await this.transport.stop(true);
    this.activity.clear();
  }

  /** Rejects late work rather than resurrecting a source stopped by the user. */
  private requireAvailable(): void {
    if (this.disposed) throw new CodexProcessError("This Codex source connection was stopped. Retry with a new connection.");
  }

  /**
   * Sends a JSON-RPC request and waits for its correlated response.
   *
   * @param method JSON-RPC method name to invoke.
   * @param params Optional request parameters.
   * @returns Promise resolved with the typed JSON-RPC result.
   */
  async request<T>(method: string, params?: unknown): Promise<T> {
    this.requireAvailable();
    if (this.resolveProcessExecutable !== undefined) {
      params = await resolveProcessRequest(method, params, this.resolveProcessExecutable);
      this.requireAvailable();
    }
    const activityRequest = this.activity.begin(method, params);
    let result: T | undefined;
    try {
      result = await this.transport.request<T>(method, params);
      return result;
    } catch (error) {
      if (error instanceof JsonRpcError) this.activity.refusedSpawn(method, params);
      throw error;
    } finally {
      this.activity.finish(activityRequest, result, params);
    }
  }

  /**
   * Sends a fire-and-forget JSON-RPC notification.
   *
   * @param method JSON-RPC method name to invoke.
   * @param params Optional notification parameters.
   * @returns Nothing.
   */
  notify(method: string, params?: unknown): void {
    this.requireAvailable();
    this.transport.notify(method, params);
  }

  /**
   * Sends a successful response to a server-initiated JSON-RPC request.
   *
   * @param id JSON-RPC identifier from the incoming server request.
   * @param result Result payload returned to the server.
   * @returns Nothing.
   */
  respond(id: JsonRpcId, result: unknown): void {
    this.requireAvailable();
    this.transport.respond(id, result);
    this.activity.resolveApproval(id);
  }

  /**
   * Rejects a server-initiated JSON-RPC request with an error response.
   *
   * @param id JSON-RPC identifier from the incoming server request.
   * @param message Error message returned to the server.
   * @returns Nothing.
   */
  rejectServerRequest(id: JsonRpcId, message: string): void {
    this.requireAvailable();
    this.transport.rejectServerRequest(id, message);
    this.activity.resolveApproval(id);
  }

  /**
   * Subscribes to JSON-RPC notifications emitted by the app-server.
   *
   * @param callback Listener invoked for each notification.
   * @returns Disposable used to remove the listener.
   */
  onNotification(callback: (notification: CodexNotification) => void): Disposable {
    return this.transport.onNotification(callback);
  }

  /**
   * Subscribes to server-originated JSON-RPC requests.
   *
   * @param callback Listener invoked for each server request.
   * @returns Disposable used to remove the listener.
   */
  onServerRequest(callback: (request: CodexServerRequest) => void): Disposable {
    return this.transport.onServerRequest(callback);
  }

  /**
   * Subscribes to transport or parsing errors raised by the client.
   *
   * @param callback Listener invoked for each emitted error.
   * @returns Disposable used to remove the listener.
   */
  onError(callback: (error: Error) => void): Disposable {
    return this.transport.onError(callback);
  }

  /**
   * Subscribes to the underlying process close event.
   *
   * @param callback Listener invoked when the app-server process exits.
   * @returns Disposable used to remove the listener.
   */
  onClose(callback: (event: { code: number | null; signal: NodeJS.Signals | null }) => void): Disposable {
    return this.transport.onClose(callback);
  }

  /**
   * Lists Codex threads through the generated typed RPC bindings.
   *
   * @param params Optional filters and pagination settings for the thread list.
   * @returns Promise resolved with the typed thread list response.
   */
  async listThreads(params: ThreadListParams = {}): Promise<ThreadListResponse> {
    return this.request<ThreadListResponse>("thread/list", params);
  }

  /**
   * Archives a Codex thread.
   *
   * @param threadId Identifier of the thread to archive.
   * @returns Empty success response.
   */
  async archiveThread(threadId: string): Promise<ThreadArchiveResponse> {
    return this.request<ThreadArchiveResponse>("thread/archive", { threadId });
  }

  /**
   * Permanently deletes a Codex thread.
   *
   * @param threadId Identifier of the thread to delete.
   * @returns Empty success response.
   */
  async deleteThread(threadId: string): Promise<ThreadDeleteResponse> {
    return this.request<ThreadDeleteResponse>("thread/delete", { threadId });
  }

  /**
   * Restores an archived Codex thread.
   *
   * @param threadId Identifier of the thread to restore.
   * @returns Promise resolved with the restored thread.
   */
  async unarchiveThread(threadId: string): Promise<ThreadUnarchiveResponse> {
    return this.request<ThreadUnarchiveResponse>("thread/unarchive", { threadId });
  }

  /**
   * Starts a new Codex thread with default persistence options.
   *
   * @param params Optional thread start parameters.
   * @returns Promise resolved with the thread start response.
   */
  async startThread(params: Partial<ThreadStartParams> = {}): Promise<ThreadStartResponse> {
    const options = this.usesDaemonSession ? params : { experimentalRawEvents: false, ...params };
    return this.request<ThreadStartResponse>("thread/start", options);
  }

  /**
   * Resumes an existing Codex thread with default persistence options.
   *
   * @param threadId Identifier of the thread to resume.
   * @param params Optional resume parameters excluding the required thread id.
   * @returns Promise resolved with the thread resume response.
   */
  async resumeThread(
    threadId: string,
    params: Partial<Omit<ThreadResumeParams, "threadId">> = {}
  ): Promise<ThreadResumeResponse> {
    return this.request<ThreadResumeResponse>("thread/resume", {
      threadId,
      ...params
    });
  }

  /** Forks an existing thread at a stable turn boundary. */
  async forkThread(params: ThreadForkParams): Promise<ThreadForkResponse> {
    return this.request<ThreadForkResponse>("thread/fork", params);
  }

  /** Replaces a paginated thread's durable history before a turn boundary. */
  async revertThread(params: ThreadRevertParams): Promise<ThreadRevertResponse> {
    return this.request<ThreadRevertResponse>("thread/revert", params);
  }

  /** Removes this client's subscription; other subscribers may keep the thread loaded. */
  async unsubscribeThread(threadId: string): Promise<ThreadUnsubscribeResponse> {
    return this.request<ThreadUnsubscribeResponse>("thread/unsubscribe", { threadId });
  }

  /**
   * Reads a file through Codex app-server filesystem access.
   *
   * @param path Absolute source-local file path.
   * @returns Base64 encoded file contents.
   */
  async readFile(path: string): Promise<FsReadFileResponse> {
    return this.request<FsReadFileResponse>("fs/readFile", { path });
  }

  /**
   * Writes a file through Codex app-server filesystem access.
   *
   * @param path Absolute source-local file path.
   * @param dataBase64 Base64 encoded file contents.
   * @returns Empty success response.
   */
  async writeFile(path: string, dataBase64: string): Promise<FsWriteFileResponse> {
    return this.request<FsWriteFileResponse>("fs/writeFile", { path, dataBase64 });
  }

  /**
   * Creates a directory through Codex app-server filesystem access.
   *
   * @param path Absolute source-local directory path.
   * @returns Empty success response.
   */
  async createDirectory(path: string): Promise<FsCreateDirectoryResponse> {
    return this.request<FsCreateDirectoryResponse>("fs/createDirectory", {
      path,
      recursive: true
    });
  }

  /**
   * Reads filesystem metadata through Codex app-server filesystem access.
   *
   * @param path Absolute source-local path.
   * @returns Path metadata.
   */
  async getMetadata(path: string): Promise<FsGetMetadataResponse> {
    return this.request<FsGetMetadataResponse>("fs/getMetadata", { path });
  }

  /**
   * Reads a thread snapshot, optionally including its turns.
   *
   * @param threadId Identifier of the thread to read.
   * @param includeTurns Whether the response should include turn data.
   * @returns Promise resolved with the thread snapshot response.
   */
  async readThread(threadId: string, includeTurns = true): Promise<ThreadReadResponse> {
    return this.request<ThreadReadResponse>("thread/read", { threadId, includeTurns });
  }

  /**
   * Drops turns from the end of a thread.
   *
   * @param params Rollback parameters.
   * @returns Promise resolved with the updated thread.
   */
  async rollbackThread(params: ThreadRollbackParams): Promise<ThreadRollbackResponse> {
    return this.request<ThreadRollbackResponse>("thread/rollback", params);
  }

  /**
   * Starts a context compaction for a thread.
   *
   * @param threadId Identifier of the thread to compact.
   * @returns Promise resolved once the request is accepted.
   */
  async compactThread(threadId: string): Promise<ThreadCompactStartResponse> {
    return this.request<ThreadCompactStartResponse>("thread/compact/start", { threadId });
  }

  /**
   * Starts an inline review of the thread's uncommitted changes.
   *
   * @param threadId Identifier of the thread to review.
   * @returns Promise resolved with the review turn metadata.
   */
  async startReview(threadId: string): Promise<ReviewStartResponse> {
    return this.request<ReviewStartResponse>("review/start", {
      threadId,
      target: { type: "uncommittedChanges" },
      delivery: "inline"
    });
  }

  /**
   * Lists turns for a thread using the generated typed RPC bindings.
   *
   * @param params Thread turns list parameters.
   * @returns Promise resolved with the turns list response.
   */
  async listThreadTurns(params: ThreadTurnsListParams): Promise<ThreadTurnsListResponse> {
    return this.request<ThreadTurnsListResponse>("thread/turns/list", params);
  }

  /**
   * Lists full items for a specific turn using the generated typed RPC bindings.
   *
   * @param params Thread turn items list parameters.
   * @returns Promise resolved with the turn items list response.
   */
  async listThreadTurnItems(
    params: ThreadItemsListParams
  ): Promise<ThreadItemsListResponse> {
    return this.request<ThreadItemsListResponse>("thread/items/list", params);
  }

  /**
   * Starts a turn inside an existing thread.
   *
   * @param params Turn start parameters.
   * @returns Promise resolved with the turn start response.
   */
  async startTurn(params: TurnStartParams): Promise<TurnStartResponse> {
    return this.request<TurnStartResponse>("turn/start", params);
  }

  /**
   * Steers an active turn inside an existing thread.
   *
   * @param params Turn steer parameters.
   * @returns Promise resolved with the turn steer response.
   */
  async steerTurn(params: TurnSteerParams): Promise<TurnSteerResponse> {
    return this.request<TurnSteerResponse>("turn/steer", params);
  }

  /**
   * Interrupts an active turn in a thread.
   *
   * @param threadId Identifier of the owning thread.
   * @param turnId Identifier of the turn to interrupt.
   * @returns Promise resolved with the turn interrupt response.
   */
  async interruptTurn(threadId: string, turnId: string): Promise<TurnInterruptResponse> {
    return this.request<TurnInterruptResponse>("turn/interrupt", { threadId, turnId });
  }

  /**
   * Renames a thread through the Codex app-server API.
   *
   * @param threadId Identifier of the thread to rename.
   * @param name New thread name.
   * @returns Promise resolved with the rename response.
   */
  async renameThread(threadId: string, name: string): Promise<ThreadSetNameResponse> {
    return this.request<ThreadSetNameResponse>("thread/name/set", { threadId, name });
  }

  /**
   * Reads the native goal attached to a thread.
   *
   * @param threadId Identifier of the thread to inspect.
   * @returns Promise resolved with the goal, or `null` when no goal exists.
   */
  async getThreadGoal(threadId: string): Promise<ThreadGoalGetResponse> {
    return this.request<ThreadGoalGetResponse>("thread/goal/get", { threadId });
  }

  /**
   * Creates or updates the native goal attached to a thread.
   *
   * @param params Native goal fields accepted by the app-server.
   * @returns Promise resolved with the resulting goal.
   */
  async setThreadGoal(params: ThreadGoalSetParams): Promise<ThreadGoalSetResponse> {
    return this.request<ThreadGoalSetResponse>("thread/goal/set", params);
  }

  /**
   * Removes the native goal attached to a thread.
   *
   * @param threadId Identifier of the thread to clear.
   * @returns Promise resolved with the clear result.
   */
  async clearThreadGoal(threadId: string): Promise<ThreadGoalClearResponse> {
    return this.request<ThreadGoalClearResponse>("thread/goal/clear", { threadId });
  }
}

export {
  readCodexCommandCandidates,
  resolveCodexCommand,
  resolveCodexCommandPath
} from "./process";
export type { ResolvedCodexCommand } from "./process";
