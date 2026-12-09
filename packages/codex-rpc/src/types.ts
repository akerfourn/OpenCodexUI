/**
 * Declares the JSON-RPC types, process abstractions, and error classes used by the Codex client.
 */
import type { ChildProcessWithoutNullStreams } from "node:child_process";

export type JsonRpcId = string | number;

/** Keeps the relay's request lifetime aligned with the main client. */
export const DEFAULT_CODEX_REQUEST_TIMEOUT_MS: number = 120_000;

export type JsonRpcRequest = {
  jsonrpc?: "2.0";
  id: JsonRpcId;
  method: string;
  params?: unknown;
};

export type JsonRpcNotification = {
  jsonrpc?: "2.0";
  method: string;
  params?: unknown;
};

export type JsonRpcSuccess = {
  jsonrpc?: "2.0";
  id: JsonRpcId;
  result: unknown;
};

export type JsonRpcFailure = {
  jsonrpc?: "2.0";
  id: JsonRpcId;
  error: {
    code?: number;
    message: string;
    data?: unknown;
  };
};

export type JsonRpcResponse = JsonRpcSuccess | JsonRpcFailure;

export type JsonRpcMessage = JsonRpcRequest | JsonRpcNotification | JsonRpcResponse;

export type CodexNotification = {
  method: string;
  params?: unknown;
};

export type CodexServerRequest = {
  id: JsonRpcId;
  method: string;
  params?: unknown;
  /** The daemon formats the approval reply for the original native request. */
  daemonApproval?: true;
};

export type Disposable = {
  dispose(): void;
};

export type ProcessLike = Pick<
  ChildProcessWithoutNullStreams,
  "stdin" | "stdout" | "stderr" | "kill" | "killed" | "pid"
> & {
  once(event: "error", listener: (error: Error) => void): unknown;
  once(event: "close", listener: (code: number | null, signal: NodeJS.Signals | null) => void): unknown;
};

export type ProcessFactory = (command: string, args: string[]) => ProcessLike;

/** Resolves host process executables only when the owner knows the source's filesystem space. */
export type ProcessExecutableResolver = (
  program: string,
  cwd: string,
  environment: Readonly<Record<string, string | null>> | undefined
) => Promise<string>;

/** Safe request metadata: command arguments, scripts, stdin and environment values are excluded. */
export interface JsonRpcRequestContext {
  method: string;
  executable?: string;
  cwd?: string;
  /** Source-native filesystem target, excluding file contents and other request payloads. */
  path?: string;
}

/** Content-free reasons why stopping an owned client could interrupt work. */
export interface CodexClientActivitySnapshot {
  requestMethods: string[];
  turnCount: number;
  threadCount: number;
  approvalCount: number;
  processCount: number;
}

export type CodexAppServerClientOptions = {
  command?: string;
  args?: string[];
  clientInfo?: {
    name: string;
    version: string;
  };
  requestTimeoutMs?: number;
  experimentalApi?: boolean;
  processFactory?: ProcessFactory;
  /** Selects daemon-owned initialization using the source's process launch policy. */
  rustCodexDaemonPath?: string;
  /** Optional source-aware resolution for process/spawn and command/exec; never starts another process. */
  resolveProcessExecutable?: ProcessExecutableResolver;
  logger?: (message: string) => void;
  stderr?: (message: string) => void;
  /** Content-free activity transitions for the owning source connection. */
  onActivityChange?: (active: boolean) => void;
  /** Tracks changing reasons even while the overall activity boolean stays true. */
  onActivityDetailsChange?: (activity: CodexClientActivitySnapshot) => void;
};

/**
 * Represents a JSON-RPC error returned by the Codex app-server.
 */
export class JsonRpcError extends Error {
  readonly code: number | undefined;
  readonly data: unknown;
  /** Metadata retained even when the server returns no error data. */
  readonly requestContext: JsonRpcRequestContext | undefined;

  /**
   * Creates a JSON-RPC error wrapper.
   *
   * @param message Human-readable error message.
   * @param code Optional JSON-RPC error code.
   * @param data Optional raw error payload.
   * @param requestContext Safe metadata about the rejected request.
   */
  constructor(message: string, code?: number, data?: unknown, requestContext?: JsonRpcRequestContext) {
    super(message);
    this.name = "JsonRpcError";
    this.code = code;
    this.data = data;
    this.requestContext = requestContext;
  }
}

/**
 * Represents a process-level failure while communicating with the Codex CLI.
 */
export class CodexProcessError extends Error {
  /**
   * Creates a process error with a normalized message.
   *
   * @param message Human-readable process failure description.
   */
  constructor(message: string) {
    super(message);
    this.name = "CodexProcessError";
  }
}
