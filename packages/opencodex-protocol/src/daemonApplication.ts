import type { OpenCodexEvent } from "./events.js";
import type { OpenCodexSettings, OpenCodexSourceKind } from "./messages.js";

/** Persisted source metadata and project count read by the daemon before live diagnostics. */
export interface DaemonSourceCatalogEntry {
  associatedProjectCount: number;
  source: {
    id: string;
    kind: OpenCodexSourceKind;
    name: string;
    settings: string;
    created_at: string;
    updated_at: string;
    last_detected_codex_version: string | null;
    last_detected_codex_at: string | null;
    last_detection_error: string | null;
  };
}

/** Selects the desktop profile and the resources available to its backend. */
export interface DaemonApplicationOpen {
  /** Initializes the default local source and live catalogue in a worker-free desktop session. */
  nativeStartup?: boolean;
  protocolVersion: 1;
  userDataPath: string;
  appVersion: string;
  projectPath: string | null;
  /** Locale used for desktop catalog ordering, with Unicode root order when omitted. */
  locale?: string;
  debugAdapterPath: string;
  /** Runtime for the bundled debug adapter. Headless callers default to Node on PATH. */
  debugAdapterExecutable?: string;
  /** Launches the adapter with the Electron executable's Node mode. */
  debugAdapterElectron?: boolean;
  /** Absolute path to the host ONNX Runtime library used for local speech inference. */
  dictationRuntimePath?: string;
  defaultCommitPromptPath: string;
  generationCommitPromptPath: string;
}

/** Supplies the compatibility worker with data read and launch details resolved by Rust. */
export interface DaemonApplicationWorkerOpen extends DaemonApplicationOpen {
  rawSettings: unknown;
  daemonPath: string;
}

/** Confirms that the worker has finished preparing the shared cache, when available. */
export interface DaemonApplicationWorkerReady {
  cacheAvailable: boolean;
  settings: OpenCodexSettings;
}

/** Uses the host's folder opening preferences for a validated local path. */
export interface FolderLinkOptions {
  mode: "external" | "system";
  command: string | null;
  containing?: boolean;
}

/** Native effects requested by the backend after application-level validation. */
export type DaemonApplicationHostRequest =
  | { type: "openExternalLink"; href: string; projectPath: string | null; command: string | null; folders?: FolderLinkOptions }
  | { type: "openProjectFolder"; path: string }
  | { type: "openProjectTerminal"; path: string }
  | { type: "pickProjectDirectory"; mode: "open" | "create" }
  | { type: "pickAttachmentFiles" }
  | { type: "pickExecutableFile" };

/** Backend output consumed by the desktop shell and standalone clients. */
export type DaemonApplicationNotice =
  | { type: "codex.worker"; handle: string; event: "stdout" | "stderr"; text: string }
  | { type: "codex.worker"; handle: string; event: "close"; code: number | null }
  | { type: "event"; event: OpenCodexEvent }
  | { type: "codex.frame"; sourceId: string; frame: Record<string, unknown> }
  | { type: "codex.disconnected"; sourceId: string; message: string | null }
  | { type: "codex.received"; method: string; bytes: number }
  | { type: "codex.processed"; durationMs: number }
  | { type: "liveCache.processed"; method: string; durationMs: number };

/** Current backend activity needed for the desktop's close confirmation. */
export interface DaemonApplicationActivity {
  hasActiveTurns: boolean;
  hasActiveDebugger: boolean;
}

/** Private local application frames. A missing result field represents a void result. */
export type DaemonApplicationFrame =
  | { kind: "request"; id: number; method: string; params?: unknown }
  | { kind: "response"; id: number; ok: true; result?: unknown }
  | { kind: "response"; id: number; ok: false; message: string }
  | { kind: "notice"; notice: DaemonApplicationNotice };
