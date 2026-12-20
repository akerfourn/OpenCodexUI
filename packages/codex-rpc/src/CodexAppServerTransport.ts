/**
 * Owns the process and JSON-RPC transport used by the Codex app-server client.
 */
import { EventEmitter } from "node:events";
import { createInterface, type Interface } from "node:readline";

import { createDisposable } from "./disposable";
import { daemonChatCall, readDaemonApproval, readDaemonChatEvent } from "./daemonChat";
import { isRecord, parseJsonRpcLine, stringifyJsonLine } from "./events";
import { defaultProcessFactory, normalizeProcessError } from "./process";
import { stopCodexProcess } from "./stopCodexProcess";
import { readRequestContext } from "./processRequest";
import { createRustCodexProcessFactory } from "./rustCodexProcess";
import type {
  CodexAppServerClientOptions,
  CodexNotification,
  CodexServerRequest,
  Disposable,
  JsonRpcId,
  JsonRpcMessage,
  JsonRpcRequest,
  JsonRpcRequestContext,
  ProcessFactory,
  ProcessLike
} from "./types";
import { CodexProcessError, DEFAULT_CODEX_REQUEST_TIMEOUT_MS, JsonRpcError } from "./types";

type PendingRequest = {
  resolve: (result: unknown) => void;
  reject: (error: Error) => void;
  timeout: NodeJS.Timeout;
  context: JsonRpcRequestContext;
};

type TransportEvents = {
  notification: [CodexNotification];
  serverRequest: [CodexServerRequest];
  error: [Error];
  close: [{ code: number | null; signal: NodeJS.Signals | null }];
};

/**
 * Manages the Codex app-server process and its JSON-RPC message transport.
 */
export class CodexAppServerTransport {
  private readonly command: string;
  private readonly args: string[];
  private readonly clientInfo: { name: string; version: string };
  private readonly requestTimeoutMs: number;
  private readonly experimentalApi: boolean;
  private readonly processFactory: ProcessFactory;
  /** Whether the process opens a private daemon session. */
  readonly opensDaemonSession: boolean;
  private readonly logger: (message: string) => void;
  private readonly stderr: (message: string) => void;
  private readonly events = new EventEmitter<TransportEvents>();
  private readonly pendingRequests = new Map<JsonRpcId, PendingRequest>();

  private process: ProcessLike | null = null;
  private stdoutReader: Interface | null = null;
  private nextId = 1;
  private startPromise: Promise<void> | null = null;
  private isInitialized = false;
  private isStopping = false;
  /** Source-native Codex home from the initialization handshake. */
  private codexHome: string | null = null;

  /**
   * Creates a transport with the process and protocol options supplied by the client.
   *
   * @param options Runtime options for launching and observing the Codex app-server.
   */
  constructor(options: CodexAppServerClientOptions = {}) {
    this.command = options.command ?? "codex";
    this.args = options.args ?? ["app-server"];
    this.clientInfo = options.clientInfo ?? { name: "OpenCodexUI", version: "unknown" };
    this.requestTimeoutMs = options.requestTimeoutMs ?? DEFAULT_CODEX_REQUEST_TIMEOUT_MS;
    this.experimentalApi = options.experimentalApi ?? true;
    const daemonPath = options.rustCodexDaemonPath;
    this.opensDaemonSession = daemonPath !== undefined;
    this.processFactory = daemonPath === undefined
      ? options.processFactory ?? defaultProcessFactory
      : createRustCodexProcessFactory(daemonPath, options.processFactory, this.requestTimeoutMs);
    this.logger = options.logger ?? (() => undefined);
    this.stderr = options.stderr ?? (() => undefined);
  }

  /** Returns the current server's storage root after the initialization handshake. */
  async getCodexHome(): Promise<string> {
    await this.start();
    if (this.codexHome === null || this.codexHome.length === 0) {
      throw new Error("This Codex version does not expose its attachment storage root.");
    }
    return this.codexHome;
  }

  /**
   * Starts the Codex app-server process and runs the JSON-RPC initialization handshake.
   *
   * @returns Promise resolved once the transport is ready to send requests.
   */
  async start(): Promise<void> {
    if (this.isInitialized) {
      return;
    }

    if (this.startPromise !== null) {
      return this.startPromise;
    }

    if (this.process !== null || this.isStopping) {
      throw new CodexProcessError("The previous Codex app-server process is still stopping.");
    }

    const starting = this.startProcess();
    this.startPromise = starting;
    try {
      await starting;
    } finally {
      if (this.startPromise === starting) this.startPromise = null;
    }
  }

  /**
   * Stops the Codex app-server process and rejects outstanding requests.
   *
   * @returns Promise resolved once local process state has been cleared.
   */
  async stop(waitForExit = false): Promise<void> {
    const waitForShutdown = waitForExit || this.opensDaemonSession;
    this.isStopping = true;
    this.rejectPendingRequests(new CodexProcessError("Codex app-server stopped."));
    this.isInitialized = false;
    this.startPromise = null;
    this.codexHome = null;

    this.stdoutReader?.close();
    this.stdoutReader = null;

    const process = this.process;

    if (process === null) {
      this.isStopping = false;
      return;
    }

    if (process.killed && !waitForShutdown) {
      this.isStopping = false;
      return;
    }

    // Keep draining the pipe after detaching the parser so the relay can flush and exit.
    process.stdout.resume();
    try {
      if (waitForShutdown) await stopCodexProcess(process);
      else process.kill();
      if (this.process === process) {
        this.process = null;
        this.isStopping = false;
      }
    } catch (error) {
      this.logger(`Codex app-server shutdown kill failed: ${String(error)}`);
      this.isStopping = false;
      if (waitForShutdown) throw error;
    }
  }

  /**
   * Sends a JSON-RPC request and waits for its correlated response.
   *
   * @param method JSON-RPC method name to invoke.
   * @param params Optional request parameters.
   * @returns Promise resolved with the typed JSON-RPC result.
   */
  async request<T>(method: string, params?: unknown): Promise<T> {
    if (!this.isInitialized) {
      await this.start();
    }
    return await this.sendRequest<T>(method, params);
  }

  /** Sends a correlated request on the current pipe, including during startup. */
  private async sendRequest<T>(method: string, params?: unknown): Promise<T> {
    const process = this.requireProcess();
    const id = this.nextId;
    this.nextId += 1;

    const request: JsonRpcRequest = {
      jsonrpc: "2.0",
      id,
      ...(this.opensDaemonSession ? daemonChatCall(method, params) : { method, params })
    };

    return new Promise<T>((resolve, reject) => {
      const timeout = setTimeout(() => {
        this.pendingRequests.delete(id);
        reject(new CodexProcessError(`Timed out waiting for response to ${method}.`));
      }, this.requestTimeoutMs);

      this.pendingRequests.set(id, {
        resolve: (result) => resolve(result as T),
        reject,
        timeout,
        context: readRequestContext(method, params)
      });

      process.stdin.write(stringifyJsonLine(request));
    });
  }

  /**
   * Sends a fire-and-forget JSON-RPC notification.
   *
   * @param method JSON-RPC method name to invoke.
   * @param params Optional notification parameters.
   * @returns Nothing.
   */
  notify(method: string, params?: unknown): void {
    const process = this.requireProcess();
    process.stdin.write(
      stringifyJsonLine({
        jsonrpc: "2.0",
        method,
        params
      })
    );
  }

  /**
   * Sends a successful response to a server-initiated JSON-RPC request.
   *
   * @param id JSON-RPC identifier from the incoming server request.
   * @param result Result payload returned to the server.
   * @returns Nothing.
   */
  respond(id: JsonRpcId, result: unknown): void {
    const process = this.requireProcess();
    process.stdin.write(
      stringifyJsonLine({
        jsonrpc: "2.0",
        id,
        result
      })
    );
  }

  /**
   * Rejects a server-initiated JSON-RPC request with an error response.
   *
   * @param id JSON-RPC identifier from the incoming server request.
   * @param message Error message returned to the server.
   * @returns Nothing.
   */
  rejectServerRequest(id: JsonRpcId, message: string): void {
    const process = this.requireProcess();
    process.stdin.write(
      stringifyJsonLine({
        jsonrpc: "2.0",
        id,
        error: {
          code: -32000,
          message
        }
      })
    );
  }

  /**
   * Subscribes to JSON-RPC notifications emitted by the app-server.
   *
   * @param callback Listener invoked for each notification.
   * @returns Disposable used to remove the listener.
   */
  onNotification(callback: (notification: CodexNotification) => void): Disposable {
    this.events.on("notification", callback);
    return createDisposable(() => this.events.off("notification", callback));
  }

  /**
   * Subscribes to server-originated JSON-RPC requests.
   *
   * @param callback Listener invoked for each server request.
   * @returns Disposable used to remove the listener.
   */
  onServerRequest(callback: (request: CodexServerRequest) => void): Disposable {
    this.events.on("serverRequest", callback);
    return createDisposable(() => this.events.off("serverRequest", callback));
  }

  /**
   * Subscribes to transport or parsing errors raised by the client.
   *
   * @param callback Listener invoked for each emitted error.
   * @returns Disposable used to remove the listener.
   */
  onError(callback: (error: Error) => void): Disposable {
    this.events.on("error", callback);
    return createDisposable(() => this.events.off("error", callback));
  }

  /**
   * Subscribes to the underlying process close event.
   *
   * @param callback Listener invoked when the app-server process exits.
   * @returns Disposable used to remove the listener.
   */
  onClose(callback: (event: { code: number | null; signal: NodeJS.Signals | null }) => void): Disposable {
    this.events.on("close", callback);
    return createDisposable(() => this.events.off("close", callback));
  }

  /**
   * Starts the underlying process and installs all transport listeners.
   *
   * @returns Promise resolved once initialization has completed.
   */
  private async startProcess(): Promise<void> {
    this.logger(`Starting ${this.command} ${this.args.join(" ")}`);

    try {
      this.process = this.processFactory(this.command, this.args);
    } catch (error) {
      throw normalizeProcessError(error, this.command);
    }

    const process = this.process;
    this.stdoutReader = createInterface({ input: process.stdout });
    this.stdoutReader.on("line", (line) => {
      if (this.process === process && !this.isStopping) this.handleLine(line);
    });

    process.stderr.on("data", (chunk: Buffer | string) => {
      const message = String(chunk).trim();
      this.logger(`[codex stderr] ${message}`);
      this.stderr(message);
    });

    process.once("error", (error: Error) => {
      if (this.process !== process) return;
      if (this.isStopping) {
        this.logger(`Codex app-server process error during shutdown: ${error.message}`);
        return;
      }

      const processError = normalizeProcessError(error, this.command);
      this.rejectPendingRequests(processError);
      this.events.emit("error", processError);
    });

    process.stdin.on("error", (error: Error) => {
      this.logger("Codex app-server input failed: " + error.message);
      if (this.process === process && !this.isStopping) {
        this.rejectPendingRequests(normalizeProcessError(error, this.command));
      }
    });

    process.once("close", (code: number | null, signal: NodeJS.Signals | null) => {
      if (this.process !== process) return;
      const wasStopping = this.isStopping;
      this.isStopping = false;
      this.isInitialized = false;
      this.codexHome = null;
      this.process = null;

      if (!wasStopping) {
        this.rejectPendingRequests(new CodexProcessError("Codex app-server process exited."));
        this.events.emit("close", { code, signal });
      }
    });

    try {
      const codexHome = await this.initialize();
      if (this.process !== process || this.isStopping) {
        throw new CodexProcessError("Codex session initialization was interrupted.");
      }
      this.codexHome = codexHome;
      this.isInitialized = true;
    } catch (error) {
      if (this.process === process && !this.isStopping) {
        try {
          await this.stop(true);
        } catch (shutdownError) {
          this.logger(`Failed to stop an uninitialized Codex process: ${String(shutdownError)}`);
        }
      }
      throw error;
    }
  }

  /**
   * Opens the daemon session or sends the direct Codex handshake.
   */
  private async initialize(): Promise<string | null> {
    if (this.opensDaemonSession) {
      const response = await this.sendRequest<unknown>("opencodex/session/open", {
        protocolVersion: 1,
        clientInfo: this.clientInfo,
        experimentalApi: this.experimentalApi
      });
      if (!isRecord(response) || response.status !== "ready"
        || (typeof response.codexHome !== "string" && response.codexHome !== null)) {
        throw new CodexProcessError("The Rust daemon returned an invalid session readiness response.");
      }
      return response.codexHome;
    }
    const response = await this.sendRequest<{ codexHome?: string }>("initialize", {
      clientInfo: this.clientInfo,
      capabilities: {
        experimentalApi: this.experimentalApi,
        requestAttestation: false
      }
    });

    this.notify("initialized");
    return response.codexHome ?? null;
  }

  /**
   * Parses an incoming stdout line and dispatches it to the appropriate event channel.
   *
   * @param line Raw JSON-RPC line emitted by the app-server.
   * @returns Nothing.
   */
  private handleLine(line: string): void {
    let message: JsonRpcMessage;

    try {
      message = parseJsonRpcLine(line);
    } catch (error) {
      const parseError = error instanceof Error ? error : new Error(String(error));
      this.events.emit("error", parseError);
      return;
    }

    if ("id" in message && ("result" in message || "error" in message)) {
      this.handleResponse(message);
      return;
    }

    if ("id" in message && "method" in message) {
      const request = {
        id: message.id,
        method: message.method,
        params: message.params
      };
      this.events.emit("serverRequest", this.opensDaemonSession ? readDaemonApproval(request) : request);
      return;
    }

    if ("method" in message) {
      const notification = {
        method: message.method,
        params: message.params
      };
      this.events.emit("notification", this.opensDaemonSession ? readDaemonChatEvent(notification) : notification);
    }
  }

  /**
   * Resolves or rejects the pending promise associated with a JSON-RPC response.
   *
   * @param message Parsed JSON-RPC response message.
   * @returns Nothing.
   */
  private handleResponse(message: JsonRpcMessage): void {
    if (!("id" in message)) {
      return;
    }

    const pending = this.pendingRequests.get(message.id);

    if (pending === undefined) {
      return;
    }

    this.pendingRequests.delete(message.id);
    clearTimeout(pending.timeout);

    if ("error" in message) {
      const messageText = isRecord(message.error)
        ? String(message.error.message ?? "Unknown JSON-RPC error")
        : "Unknown JSON-RPC error";
      const code = isRecord(message.error) && typeof message.error.code === "number"
        ? message.error.code
        : undefined;
      const data = isRecord(message.error) ? message.error.data : undefined;
      pending.reject(new JsonRpcError(messageText, code, data, pending.context));
      return;
    }

    if ("result" in message) {
      pending.resolve(message.result);
    }
  }

  /**
   * Rejects every pending request with the provided process-level error.
   *
   * @param error Error propagated to all pending request promises.
   * @returns Nothing.
   */
  private rejectPendingRequests(error: Error): void {
    for (const pending of this.pendingRequests.values()) {
      clearTimeout(pending.timeout);
      pending.reject(error);
    }

    this.pendingRequests.clear();
  }

  /**
   * Returns the active child process or raises a normalized process error.
   *
   * @returns Running child process instance.
   */
  private requireProcess(): ProcessLike {
    if (this.process === null) {
      throw new CodexProcessError("Codex app-server is not running.");
    }

    return this.process;
  }
}
