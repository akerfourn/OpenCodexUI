import { randomUUID } from "node:crypto";
import { EventEmitter } from "node:events";
import { PassThrough, Writable } from "node:stream";
import type { ProcessLike } from "@open-codex-ui/codex-rpc";
import type { OpenCodexBackendOptions } from "@open-codex-ui/opencodex-core";
import type { DaemonApplicationNotice } from "@open-codex-ui/opencodex-protocol";
import type { ApplicationPipe } from "./ApplicationPipe.js";

/** Provides virtual subprocess pipes while Rust owns and reaps each actual source process. */
export class DaemonSourceProcesses {
  private readonly processes = new Map<string, SourceProcess>();

  /** Connects source processes to the private daemon pipe. */
  constructor(private readonly pipe: ApplicationPipe) {}

  /** Preserves the existing process factory API used by the Codex RPC transport. */
  readonly launcher: NonNullable<OpenCodexBackendOptions["sourceProcessLauncher"]> = (sourceId) => (
    command, args, options
  ) => {
    const handle = randomUUID();
    const opening = this.pipe.request<void>("codex.worker.open", {
      sourceId, handle, command, args, cwd: options?.cwd ?? process.cwd(), env: options?.env ?? process.env
    });
    const sourceProcess = new SourceProcess(
      opening,
      (frame) => this.pipe.request("codex.worker.send", { sourceId, handle, frame }),
      () => this.pipe.request("codex.worker.close", { sourceId, handle })
    );
    this.processes.set(handle, sourceProcess);
    sourceProcess.once("close", () => this.processes.delete(handle));
    return sourceProcess;
  };

  /** Routes notifications to the generation that opened the virtual pipes. */
  notice(notice: DaemonApplicationNotice): void {
    if (notice.type !== "codex.worker") return;
    const process = this.processes.get(notice.handle);
    if (notice.event === "close") process?.finish(notice.code);
    else process?.[notice.event].write(notice.text);
  }

  /** Retires local adapters when the owning application daemon shuts down. */
  disconnect(): void {
    for (const process of this.processes.values()) process.finish(null);
  }
}

/** Implements the pipes and close event consumed by the existing JSON-RPC client. */
class SourceProcess extends EventEmitter implements ProcessLike {
  readonly stdout = new PassThrough();
  readonly stderr = new PassThrough();
  readonly pid = undefined;
  readonly stdin: Writable;
  killed = false;
  private closed = false;
  private stopping: Promise<void> | undefined;

  /** Orders each frame after startup and closes via an acknowledged daemon request. */
  constructor(
    private readonly opened: Promise<void>,
    send: (frame: unknown) => Promise<void>,
    private readonly closeProcess: () => Promise<void>
  ) {
    super();
    this.stdin = new Writable({
      write: (chunk: Buffer, _encoding, done) => {
        void this.opened.then(() => send(JSON.parse(String(chunk)))).then(
          () => done(), error => done(error)
        );
      },
      final: done => {
        void this.close().then(() => done(), error => done(error));
      }
    });
    void opened.catch((error: unknown) => {
      if (this.closed) return;
      this.emit("error", error);
      this.finish(null);
    });
  }

  /** Requests shutdown without using a host PID. */
  kill(): boolean {
    if (this.closed) return false;
    this.killed = true;
    void this.close().catch(error => {
      if (!this.closed) this.stdin.destroy(error);
    });
    return true;
  }

  /** Ends the virtual pipes exactly once after termination is confirmed. */
  finish(code: number | null): void {
    if (this.closed) return;
    this.closed = true;
    this.stdout.end();
    this.stderr.end();
    this.emit("close", code, null);
  }

  /** Waits for the owned launch to settle before asking Rust to reap it. */
  private async close(): Promise<void> {
    if (this.closed) return;
    this.stopping ??= this.opened.then(this.closeProcess).then(() => this.finish(0));
    await this.stopping;
  }
}
