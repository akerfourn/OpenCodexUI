import { spawn, type ChildProcessByStdio } from "node:child_process";
import type { Readable, Writable } from "node:stream";
import type {
  DaemonApplicationActivity, DaemonApplicationHostRequest, OpenCodexHtmlPreviewSession,
  OpenCodexRequest, OpenCodexSettings
} from "@open-codex-ui/opencodex-protocol";
import type { DictationBackend } from "../dictation/DictationBackend.js";
import { ApplicationPipe } from "./ApplicationPipe.js";
import { UncleanBackendExitError, type DesktopBackend, type DesktopBackendOptions } from "./DesktopBackend.js";

const START_TIMEOUT_MS = 10_000;
const ACTIVITY_TIMEOUT_MS = 1_000;
const RENDERER_RESET_TIMEOUT_MS = 3_000;
const STOP_GRACE_MS = 3_700;
const FORCE_STOP_MS = 750;

type DaemonChild = ChildProcessByStdio<Writable, Readable, null>;
type DaemonExit = { code: number | null; signal: NodeJS.Signals | null };

/** Forwards application requests to one Rust daemon and tracks desktop preview capabilities. */
export class DaemonDesktopBackend implements DesktopBackend {
  readonly dictation: DictationBackend;
  private readonly previews = new Map<string, string>();
  private previewGeneration = 0;
  private shutdown: Promise<void> | undefined;

  /** Uses the daemon's settings snapshot for native UI initialization. */
  private constructor(
    readonly initialSettings: OpenCodexSettings,
    private readonly child: DaemonChild,
    private readonly exited: Promise<DaemonExit>,
    private readonly pipe: ApplicationPipe,
    options: DesktopBackendOptions
  ) {
    this.dictation = {
      transcribe: (input) => this.pipe.request("dictation.transcribe", input),
      cancel: (sessionId) => this.pipe.request("dictation.cancel", sessionId)
    };
    void pipe.closed.then(() => {
      if (this.shutdown !== undefined) return;
      this.previews.clear();
      options.notice({ type: "event", event: {
        type: "connection.status", status: "error", message: "The OpenCodexUI daemon disconnected."
      } });
    });
  }

  /** Starts the local Rust server and negotiates the application protocol before showing the renderer. */
  static async start(
    daemonPath: string, options: DesktopBackendOptions, workerPath?: string
  ): Promise<DaemonDesktopBackend> {
    const args = ["--app-stdio"];
    if (workerPath !== undefined) args.push(process.execPath, workerPath);
    const child = spawn(daemonPath, args, {
      stdio: ["pipe", "pipe", "inherit"], windowsHide: true
    });
    const pipe = new ApplicationPipe(child.stdout, child.stdin, {
      request(method, params) {
        if (method !== "host.request") throw new Error("Unknown desktop host method.");
        return options.host(params as DaemonApplicationHostRequest);
      },
      notice: options.notice
    });
    child.on("error", (error) => pipe.close(error));
    const exited = new Promise<DaemonExit>((resolve) => {
      child.once("close", (code, signal) => {
        pipe.close(new Error("The OpenCodexUI daemon disconnected."));
        resolve({ code, signal });
      });
    });
    try {
      const settings = await pipe.request<OpenCodexSettings>("open", options.open, START_TIMEOUT_MS);
      if (settings === null || typeof settings !== "object") throw new Error("Daemon returned invalid startup settings.");
      return new DaemonDesktopBackend(settings, child, exited, pipe, options);
    } catch (error) {
      await stop(child, exited).catch(() => undefined);
      throw error;
    }
  }

  /** Passes ordinary application requests through and mirrors trusted preview grants. */
  async request(request: OpenCodexRequest): Promise<unknown> {
    if (request.type === "filePreview.close") this.previews.delete(request.id);
    if (request.type !== "filePreview.open") return await this.pipe.request("request", request);
    const generation = this.previewGeneration;
    const result = await this.pipe.request<OpenCodexHtmlPreviewSession>("request", request);
    if (generation !== this.previewGeneration) {
      await this.pipe.request("request", { type: "filePreview.close", id: result.id });
      throw new Error("The renderer changed before the HTML preview was ready.");
    }
    const parsed = new URL(result.url);
    if (parsed.protocol !== "http:" || parsed.hostname !== "127.0.0.1"
      || parsed.pathname.split("/")[1] !== result.id) {
      throw new Error("The backend returned an invalid HTML preview URL.");
    }
    this.previews.set(result.id, parsed.origin);
    return result;
  }

  /** Queries live state only when the application is preparing to close. */
  async activity(): Promise<DaemonApplicationActivity> {
    return await this.pipe.request("activity", undefined, ACTIVITY_TIMEOUT_MS);
  }

  /** Authorizes navigation only to a capability issued to this renderer. */
  isFilePreviewUrl(url: string): boolean {
    try {
      const parsed = new URL(url);
      return this.previews.get(parsed.pathname.split("/")[1] ?? "") === parsed.origin;
    } catch {
      return false;
    }
  }

  /** Revokes local navigation rights before asking the server to release renderer resources. */
  async resetRenderer(): Promise<void> {
    this.previewGeneration += 1;
    this.previews.clear();
    await this.pipe.request("renderer.reset", undefined, RENDERER_RESET_TIMEOUT_MS);
  }

  /** Records native errors through the backend without replacing the original renderer error. */
  reportError(request: OpenCodexRequest, error: unknown): void {
    const message = error instanceof Error ? error.message : String(error);
    const report = request.type.startsWith("dictation.") ? { type: request.type } : request;
    void this.pipe.request("error.report", { request: report, message }, ACTIVITY_TIMEOUT_MS).catch(() => undefined);
  }

  /** Ends the application session and waits for the Rust supervisor to release its worker. */
  dispose(): Promise<void> {
    this.previews.clear();
    this.previewGeneration += 1;
    this.shutdown ??= stop(this.child, this.exited);
    return this.shutdown;
  }
}

/** Gives the supervisor time to finish its own graceful shutdown before terminating it. */
async function stop(child: DaemonChild, exited: Promise<DaemonExit>): Promise<void> {
  child.stdin.end();
  const exit = await waitWithin(exited, STOP_GRACE_MS);
  if (exit?.code === 0) return;
  if (exit === undefined) {
    child.kill("SIGKILL");
    const forcedExit = await waitWithin(exited, FORCE_STOP_MS);
    if (forcedExit === undefined) {
      throw new Error("The OpenCodexUI daemon did not exit during shutdown.");
    }
    throw new UncleanBackendExitError("The OpenCodexUI daemon was stopped after a shutdown timeout.");
  }
  throw new UncleanBackendExitError(`The OpenCodexUI daemon stopped with code ${exit.code}, signal ${exit.signal}.`);
}

/** Bounds a shutdown wait without leaving its timer running after the process exits. */
async function waitWithin<T>(operation: Promise<T>, timeoutMs: number): Promise<T | undefined> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    const timeout = new Promise<undefined>((resolve) => {
      timer = setTimeout(() => resolve(undefined), timeoutMs);
    });
    return await Promise.race([operation, timeout]);
  } finally {
    clearTimeout(timer);
  }
}
