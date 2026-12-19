import { OpenCodexBackendRuntime, OpenCodexRequestRouter, type OpenCodexBackendOptions } from "@open-codex-ui/opencodex-core";
import {
  isDebugActive, type DaemonApplicationActivity, type OpenCodexAttachment,
  type OpenCodexRequest, type OpenCodexSettings
} from "@open-codex-ui/opencodex-protocol";
import type { OpenCodexCacheRepository } from "@open-codex-ui/opencodex-cache";
import { createCacheRepository } from "../electronCacheRepository.js";
import { EmojiCatalogStore } from "../emojiCatalogStore.js";
import { ensureProjectDirectory } from "../projectDirectory.js";
import type { DictationBackend } from "../dictation/DictationBackend.js";
import type { DesktopBackend, DesktopBackendOptions } from "./DesktopBackend.js";

/** Provides existing application services for the compatibility worker and direct comparison mode. */
export class LegacyDesktopBackend implements DesktopBackend {
  readonly dictation: DictationBackend;
  /** Indicates whether the shared cache opened and finished its migrations. */
  readonly cacheAvailable: boolean;
  private readonly runtime: OpenCodexBackendRuntime;
  private readonly router: OpenCodexRequestRouter;
  private readonly emojiCatalog: EmojiCatalogStore;

  /** Prepares the shared cache before the runtime can dispatch any compatibility requests. */
  static async start(
    settings: OpenCodexSettings,
    options: DesktopBackendOptions,
    saveSettings: (next: OpenCodexSettings) => Promise<void>,
    daemonPath?: string,
    daemonServices?: Pick<OpenCodexBackendOptions, "publishProjectCatalog" | "readSourceCatalog" | "sourceProcessLauncher">
  ): Promise<LegacyDesktopBackend> {
    const repository = await createCacheRepository(options.open.userDataPath);
    return new LegacyDesktopBackend(settings, options, saveSettings, repository, daemonPath, daemonServices);
  }

  /** Wires source, cache and host ports without importing Electron. */
  private constructor(
    readonly initialSettings: OpenCodexSettings,
    options: DesktopBackendOptions,
    saveSettings: (settings: OpenCodexSettings) => Promise<void>,
    cacheRepository: OpenCodexCacheRepository | null,
    daemonPath?: string,
    daemonServices?: Pick<OpenCodexBackendOptions, "publishProjectCatalog" | "readSourceCatalog" | "sourceProcessLauncher">
  ) {
    const { open, host, notice } = options;
    this.emojiCatalog = new EmojiCatalogStore(open.userDataPath);
    this.cacheAvailable = cacheRepository !== null;
    this.runtime = new OpenCodexBackendRuntime({
      debugAdapter: { executable: process.execPath, electron: true, entrypoint: open.debugAdapterPath },
      rustCodexDaemonPath: daemonPath,
      ...daemonServices,
      settings: initialSettings,
      projectPath: open.projectPath,
      appVersion: open.appVersion,
      cacheRepository,
      userDataPath: open.userDataPath,
      defaultCommitPromptPath: open.defaultCommitPromptPath,
      generationCommitPromptPath: open.generationCommitPromptPath,
      saveSettings,
      async openExternalLink(href, projectPath, command, folders) {
        await host({ type: "openExternalLink", href, projectPath, command, folders });
      },
      async openProjectFolder(path) { await host({ type: "openProjectFolder", path }); },
      async openProjectTerminal(path) { await host({ type: "openProjectTerminal", path }); },
      async pickProjectDirectory(mode) {
        return await host({ type: "pickProjectDirectory", mode }) as string | null;
      },
      async pickAttachmentFiles() {
        return await host({ type: "pickAttachmentFiles" }) as OpenCodexAttachment[];
      },
      async pickExecutableFile() {
        return await host({ type: "pickExecutableFile" }) as string | null;
      },
      ensureProjectDirectory,
      onCodexNotificationReceived: (method, bytes) => notice({ type: "codex.received", method, bytes }),
      onCodexNotificationProcessed: (_method, durationMs) => notice({ type: "codex.processed", durationMs }),
      onLiveCacheNotificationProcessed: (method, durationMs) => notice({ type: "liveCache.processed", method, durationMs }),
      logger: (message) => console.error(`[OpenCodexUI] ${message}`),
      emit: (event) => notice({ type: "event", event })
    });
    this.router = new OpenCodexRequestRouter(this.runtime);
    this.dictation = this.runtime.dictation;
  }

  /** Uses the original router for requests still implemented in TypeScript. */
  async request(request: OpenCodexRequest): Promise<unknown> {
    if (request.type === "emojiCatalog.get") return await this.emojiCatalog.get();
    if (request.type === "emojiCatalog.update") return await this.emojiCatalog.update(request.overrides);
    return await this.router.handleRequest(request);
  }

  /** Describes active turns and the debugger before desktop shutdown. */
  async activity(): Promise<DaemonApplicationActivity> {
    return {
      hasActiveTurns: this.runtime.hasActiveTurns(),
      hasActiveDebugger: isDebugActive(this.runtime.debug.snapshot().session)
    };
  }

  /** Checks the live preview capability used in direct mode. */
  isFilePreviewUrl(url: string): boolean {
    return this.runtime.filePreviews.isActiveUrl(url);
  }

  /** Releases renderer-owned previews and source dictation on navigation or failure. */
  async resetRenderer(): Promise<void> {
    this.runtime.filePreviews.clear();
    await this.runtime.dictation.dispose();
  }

  /** Reports a native error through the existing request diagnostics. */
  reportError(request: OpenCodexRequest, error: unknown): never {
    this.runtime.handleRequestError(request, error);
  }

  /** Closes source sessions and the cache before the backend exits. */
  async dispose(): Promise<void> {
    await this.runtime.dispose();
  }
}
