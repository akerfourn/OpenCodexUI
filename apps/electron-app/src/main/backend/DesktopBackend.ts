import type {
  DaemonApplicationActivity, DaemonApplicationHostRequest, DaemonApplicationNotice,
  DaemonApplicationOpen, OpenCodexRequest, OpenCodexSettings
} from "@open-codex-ui/opencodex-protocol";
import type { DictationBackend } from "../dictation/DictationBackend.js";

/** Signals a shutdown failure after the backend process was confirmed to have exited. */
export class UncleanBackendExitError extends Error {}

/** The desktop only uses application DTOs and handles its host-specific effects. */
export interface DesktopBackend {
  readonly initialSettings: OpenCodexSettings;
  readonly dictation: DictationBackend;
  request(request: OpenCodexRequest): Promise<unknown>;
  activity(): Promise<DaemonApplicationActivity>;
  isFilePreviewUrl(url: string): boolean;
  resetRenderer(): Promise<void>;
  reportError(request: OpenCodexRequest, error: unknown): void;
  dispose(): Promise<void>;
}

/** Backend startup inputs shared by direct comparison and the daemon launcher. */
export interface DesktopBackendOptions {
  open: DaemonApplicationOpen;
  host(request: DaemonApplicationHostRequest): unknown | Promise<unknown>;
  notice(notice: DaemonApplicationNotice): void;
}
