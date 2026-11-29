import { createInterface, type Interface } from "node:readline";
import type { Readable, Writable } from "node:stream";
import type { DaemonApplicationFrame, DaemonApplicationNotice } from "@open-codex-ui/opencodex-protocol";

const DAEMON_CALLBACK_ID_START = 2 ** 52;

interface PendingCall {
  resolve(value: unknown): void;
  reject(error: Error): void;
  timeout?: ReturnType<typeof setTimeout>;
}

interface ApplicationPipeOptions {
  request(method: string, params: unknown): unknown | Promise<unknown>;
  notice?(notice: DaemonApplicationNotice): void;
}

/** Exchanges independent requests and notifications over a private pair of pipes. */
export class ApplicationPipe {
  /** Completes on EOF, failure or an explicit disconnect. */
  readonly closed: Promise<void>;
  /** Resolves the lifetime notification after pending calls have failed. */
  private resolveClosed!: () => void;
  /** Delimits frames without holding up incoming reverse calls. */
  private readonly reader: Interface;
  /** Requests from this peer awaiting a response. */
  private readonly calls = new Map<number, PendingCall>();
  /** Uses the portion of the ID space assigned to TypeScript peers. */
  private nextId = 1;
  /** The first pipe failure also prevents new requests from being written. */
  private error: Error | null = null;

  /** Reads a reply even while a local handler is awaiting a reverse call. */
  constructor(input: Readable, private readonly output: Writable, private readonly options: ApplicationPipeOptions) {
    this.closed = new Promise<void>(resolve => { this.resolveClosed = resolve; });
    this.reader = createInterface({ input, crlfDelay: Infinity });
    this.reader.on("line", (line: string) => this.receive(line));
    this.reader.on("close", () => this.close());
    this.reader.on("error", (error: Error) => this.close(error));
    output.on("error", (error) => this.close(error));
  }

  /** Calls the other side. Only operations with a known deadline use a timeout. */
  async request<T>(method: string, params?: unknown, timeoutMs?: number): Promise<T> {
    if (this.error !== null) throw this.error;
    if (this.nextId >= DAEMON_CALLBACK_ID_START) throw new Error("The application has exhausted its request IDs.");
    const id = this.nextId++;
    const payload = this.encode({ kind: "request", id, method, params });
    return await new Promise<T>((resolve, reject) => {
      const call: PendingCall = { resolve: (value) => resolve(value as T), reject };
      if (timeoutMs !== undefined) {
        call.timeout = setTimeout(() => {
          this.calls.delete(id);
          reject(new Error("Timed out waiting for the application backend."));
        }, timeoutMs);
      }
      this.calls.set(id, call);
      this.write(payload);
    });
  }

  /** Sends an ordered update without creating a pending request. */
  notify(notice: DaemonApplicationNotice): void {
    this.send({ kind: "notice", notice });
  }

  /** Rejects all outstanding operations and stops dispatching new work. */
  close(error = new Error("The application backend disconnected.")): void {
    if (this.error !== null) return;
    this.error = error;
    for (const call of this.calls.values()) {
      clearTimeout(call.timeout);
      call.reject(error);
    }
    this.calls.clear();
    this.reader.close();
    this.resolveClosed();
  }

  /** Parses a frame without exposing its contents in diagnostics. */
  private receive(line: string): void {
    if (this.error !== null) return;
    try {
      const frame = JSON.parse(line) as DaemonApplicationFrame;
      if (frame.kind === "notice") {
        this.options.notice?.(frame.notice);
      } else if (!Number.isSafeInteger(frame.id) || frame.id < 1) {
        throw new Error("Invalid application backend message ID.");
      } else if (frame.kind === "response" && typeof frame.ok === "boolean") {
        this.complete(frame);
      } else if (frame.kind === "request" && typeof frame.method === "string") {
        void this.respond(frame);
      } else {
        throw new Error("Unsupported application backend message.");
      }
    } catch {
      this.close(new Error("Invalid frame received from the application backend."));
    }
  }

  /** Resolves only the locally originated request with this ID. */
  private complete(frame: Extract<DaemonApplicationFrame, { kind: "response" }>): void {
    const call = this.calls.get(frame.id);
    if (call === undefined) return;
    this.calls.delete(frame.id);
    clearTimeout(call.timeout);
    if (frame.ok) call.resolve(frame.result);
    else call.reject(new Error(frame.message));
  }

  /** Handles one reverse call independently of other work in flight. */
  private async respond(frame: Extract<DaemonApplicationFrame, { kind: "request" }>): Promise<void> {
    try {
      const result = await this.options.request(frame.method, frame.params);
      this.send({ kind: "response", id: frame.id, ok: true, result });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      this.send({ kind: "response", id: frame.id, ok: false, message });
    }
  }

  /** Encodes an application DTO before handing it to the pipe. */
  private encode(frame: DaemonApplicationFrame): string {
    return JSON.stringify(frame) + "\n";
  }

  /** Drops late responses after the owning process disconnects. */
  private send(frame: DaemonApplicationFrame): void {
    if (this.error === null) this.write(this.encode(frame));
  }

  /** Treats synchronous and asynchronous write failures as connection failures. */
  private write(payload: string): void {
    try {
      this.output.write(payload, (error) => {
        if (error) this.close(error);
      });
    } catch (error) {
      this.close(error instanceof Error ? error : new Error(String(error)));
    }
  }
}
