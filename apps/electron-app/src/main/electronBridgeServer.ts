/**
 * Hosts the Electron-side bridge between renderer IPC requests and the backend.
 */
import { app, BrowserWindow, ipcMain } from "electron";
import { createNativeAppUpdater } from "./asyncDebUpdater.js";
import type { IpcMainEvent } from "electron";
import path from "node:path";

import type {
  DaemonApplicationNotice,
  OpenCodexApplicationCloseRequest,
  OpenCodexEvent,
  OpenCodexRequest,
  OpenCodexSettings
} from "@open-codex-ui/opencodex-protocol";

import { DiscordPresenceService } from "./discordPresenceService.js";
import { AppUpdateService } from "./appUpdateService.js";
import { UncleanBackendExitError, type DesktopBackend } from "./backend/DesktopBackend.js";
import type { BackendPreferences } from "./backend/BackendPreferences.js";
import { DictationHostService } from "./dictation/DictationHostService.js";
import {
  PerformanceMonitoringService,
  type OpenCodexProcessPerformanceMetric
} from "./performanceMonitoringService.js";
import { DesktopNotificationService } from "./desktopNotificationService.js";
import { readRendererActivityState } from "./rendererActivityPayload.js";
import { readRendererPerformanceSample } from "./rendererPerformancePayload.js";
import { ElectronNativeRequestHandler } from "./ElectronNativeRequestHandler.js";
import { configureFilePreviewNavigation } from "./filePreviewNavigation.js";

type ElectronBridgeServerOptions = {
  backend: DesktopBackend;
  backendPreferences: Pick<BackendPreferences, "get" | "set">;
  appVersion: string;
  userDataPath: string;
  openUsageHistory(sourceId: string): void;
  onSettingsUpdated(settings: OpenCodexSettings): void;
  onApplicationCloseResponse(shouldClose: boolean): void;
  onApplicationUpdateInstallStateChanged(installing: boolean): void;
  /** Reopens the daemon session if a prepared update returns an error. */
  reopenBackend?(): Promise<DesktopBackend>;
};

/**
 * Wires Electron IPC to the backend and forwards backend events to the renderer window.
 */
export class ElectronBridgeServer {
  private backend: DesktopBackend;
  private readonly backendPreferences: ElectronBridgeServerOptions["backendPreferences"];
  /** Tracks the stopped daemon while the installer owns the update. */
  private updateShutdown: Promise<void> | undefined;
  /** Keeps new renderer requests behind profile recovery after an install failure. */
  private backendRecovery: Promise<void> | undefined;
  /** Last snapshot supplied by the backend for native presentation settings. */
  private settings: OpenCodexSettings;
  /** Routes microphone recordings without adding them to the core request log. */
  private readonly dictation: DictationHostService | null;
  /** Dispatches native IPC requests before passing application requests to the selected backend. */
  private readonly nativeRequestHandler: ElectronNativeRequestHandler;
  private readonly discordPresenceService: DiscordPresenceService;
  private readonly performanceMonitoringService: PerformanceMonitoringService;
  private readonly desktopNotificationService: DesktopNotificationService;
  private readonly appUpdateService: AppUpdateService;
  private readonly logger: (message: string) => void;
  private readonly openUsageHistoryWindow: (sourceId: string) => void;
  private readonly onSettingsUpdated: (settings: OpenCodexSettings) => void;
  private readonly onApplicationCloseResponse: (shouldClose: boolean) => void;
  private window: BrowserWindow | null = null;
  private pendingProjectActivity = false;
  private isDisposed = false;

  /**
   * Connects the native shell to an already opened backend.
   *
   * @param options Settings, project context, and persistence callbacks used by the backend.
   */
  constructor(options: ElectronBridgeServerOptions) {
    this.backend = options.backend;
    this.backendPreferences = options.backendPreferences;
    const settings = this.backend.initialSettings;
    this.settings = settings;
    const logger = (message: string) => console.log(`[OpenCodexUI] ${message}`);
    this.logger = logger;
    this.openUsageHistoryWindow = options.openUsageHistory;
    this.onSettingsUpdated = options.onSettingsUpdated;
    this.onApplicationCloseResponse = options.onApplicationCloseResponse;
    const reopenBackend = options.reopenBackend;
    this.appUpdateService = new AppUpdateService({
      currentVersion: options.appVersion,
      isPackaged: isAutomaticUpdateSupported(),
      allowPrerelease: settings.allowPrereleaseUpdates === true,
      emit: (state) => this.emit({ type: "app.update.state", state }),
      log: (level, message) => logger(`[updater:${level}] ${message}`),
      onInstallStateChanged: (installing) => {
        options.onApplicationUpdateInstallStateChanged(installing);
        if (!installing && reopenBackend !== undefined) this.recoverFromUpdateFailure(reopenBackend);
      },
      prepareInstall: reopenBackend === undefined ? undefined : () => {
        this.updateShutdown = Promise.resolve(this.backendRecovery).then(() => this.backend.dispose());
        return this.updateShutdown;
      }
    }, isAutomaticUpdateSupported() ? createNativeAppUpdater() : undefined);

    this.dictation = options.backendPreferences.get().runningBackend === "rust" ? null : new DictationHostService(
      options.userDataPath, path.join(__dirname, "dictation.worker.mjs"),
      () => this.settings, {
        transcribe: (input) => this.backend.dictation.transcribe(input),
        cancel: (sessionId) => this.backend.dictation.cancel(sessionId)
      },
      (state) => this.emit({ type: "dictation.models.state", state })
    );
    this.performanceMonitoringService = new PerformanceMonitoringService(settings, {
      createLog: async (message, details) => {
        await this.backend.request({ type: "logs.create", logType: "warning", message, details, category: "performanceSlowdown" });
      },
      readProcessMetrics
    });
    this.discordPresenceService = new DiscordPresenceService(
      settings.discordRichPresenceEnabled,
      logger
    );
    this.desktopNotificationService = new DesktopNotificationService({
      settings,
      focusWindow: () => this.focusWindow(),
      navigateToThread: (sourceId, threadId) => this.emit({
        type: "app.navigation.requested",
        sourceId,
        threadId
      }),
      resolveApproval: (approvalId, decision) => {
        void this.backend.request({ type: "approval.respond", approvalId, decision }).catch(error => {
          logger(`desktop approval could not be sent: ${String(error)}`);
        });
      },
      logger
    });
    this.nativeRequestHandler = new ElectronNativeRequestHandler({
      dictation: this.dictation,
      appUpdates: this.appUpdateService,
      discordPresence: this.discordPresenceService,
      getMainWebContentsId: () => this.window?.webContents.id,
      openDeveloperTools: () => this.openDeveloperTools(),
      openUsageHistory: (sourceId) => this.openUsageHistoryWindow(sourceId),
      handleBackendRequest: (request) => this.handleBackendRequest(request),
      reportError: (request, error) => this.backend.reportError(request, error)
    });
  }

  /**
   * Registers the browser window that should receive backend events.
   *
   * @param window Renderer window connected to the OpenCodexUI session.
   */
  attachWindow(window: BrowserWindow): void {
    this.window = window;
    configureFilePreviewNavigation(window.webContents, url => this.backend.isFilePreviewUrl(url));
    const reset = () => {
      if (this.window === window) this.resetRenderer();
    };
    window.webContents.on("did-start-navigation", (_event, _url, isInPlace, isMainFrame) => {
      if (isMainFrame && !isInPlace) reset();
    });
    window.webContents.on("render-process-gone", reset);
    window.on("closed", reset);
    this.emit({ type: "app.update.state", state: this.appUpdateService.getState() });
  }

  /** Starts the delayed update check after the main renderer has been attached. */
  startApplicationUpdates(): void {
    this.appUpdateService.start();
  }

  /** Reads live server activity before showing the shutdown confirmation. */
  async readCloseActivity(): Promise<OpenCodexApplicationCloseRequest> {
    try {
      const activity = await this.backend.activity();
      return { hasActiveTurns: activity.hasActiveTurns,
        hasPendingProjectActivity: this.pendingProjectActivity || activity.hasActiveDebugger };
    } catch (error) {
      this.logger(`unable to read backend activity: ${String(error)}`);
      return { hasActiveTurns: true, hasPendingProjectActivity: this.pendingProjectActivity };
    }
  }

  /**
   * Asks the main renderer to confirm application shutdown.
   *
   * @param request Activity summary to display in the renderer dialog.
   * @returns Whether the request was sent to a live renderer window.
   */
  emitApplicationCloseRequested(request: OpenCodexApplicationCloseRequest): boolean {
    const window = this.window;

    if (window === null || window.isDestroyed() || window.webContents.isDestroyed()) {
      return false;
    }

    window.webContents.send("opencodex:application-close-requested", request);
    return true;
  }

  /**
   * Notifies the renderer that application shutdown has been confirmed.
   *
   * @returns Nothing.
   */
  emitShutdownStarted(): void {
    this.emit({ type: "app.shutdown.started" });
  }

  /**
   * Registers the IPC handler used by the renderer to send backend requests.
   *
   * @returns Nothing.
   */
  register(): void {
    ipcMain.on("opencodex:performance-sample", this.handlePerformanceSample);
    ipcMain.on("opencodex:application-activity", this.handleApplicationActivity);
    ipcMain.on("opencodex:application-close-response", this.handleApplicationCloseResponse);
    ipcMain.handle("opencodex:request", async (_event, request: OpenCodexRequest) => {
      if (_event.senderFrame !== _event.sender.mainFrame) throw new Error("Subframes cannot access application requests.");
      if (request.type === "app.backendPreferences.get" || request.type === "app.backendPreferences.set") {
        if (_event.sender.id !== this.window?.webContents.id) throw new Error("Backend preferences are only available in the main window.");
        if (request.type === "app.backendPreferences.get") return this.backendPreferences.get();
        return await this.backendPreferences.set(request.backend);
      }
      return this.nativeRequestHandler.handle(request, _event.sender.id);
    });
  }

  /** Routes backend requests and applies successful settings updates to host services. */
  private async handleBackendRequest(request: OpenCodexRequest): Promise<unknown> {
    if (this.backendRecovery !== undefined) await this.backendRecovery;
    const response = await this.backend.request(request);

    if (request.type === "settings.update" && response !== undefined) {
      const settings = response as OpenCodexSettings;
      this.settings = settings;
      this.discordPresenceService.setEnabled(settings.discordRichPresenceEnabled);
      this.performanceMonitoringService.setSettings(settings);
      this.desktopNotificationService.setSettings(settings);
      this.appUpdateService.setAllowPrerelease(settings.allowPrereleaseUpdates === true);
      this.closeDeveloperToolsWhenDisabled(settings);
      this.onSettingsUpdated(settings);
    }

    return response;
  }

  /** Reopens a clean session when an update failed after closing the daemon. */
  private recoverFromUpdateFailure(reopen: () => Promise<DesktopBackend>): void {
    const stopped = this.updateShutdown;
    if (stopped === undefined) return;
    this.updateShutdown = undefined;
    const recovery = this.resumeBackend(stopped, reopen).catch((error: unknown) => {
      this.logger(`unable to reopen the application backend: ${String(error)}`);
    });
    this.backendRecovery = recovery;
    void recovery.then(() => {
      if (this.backendRecovery === recovery) this.backendRecovery = undefined;
    });
  }

  /** Waits for the previous writer to close before reopening the same profile. */
  private async resumeBackend(stopped: Promise<void>, reopen: () => Promise<DesktopBackend>): Promise<void> {
    try {
      await stopped;
    } catch (error) {
      if (!(error instanceof UncleanBackendExitError)) throw error;
    }
    if (this.isDisposed) return;
    const backend = await reopen();
    if (this.isDisposed) {
      await backend.dispose();
      return;
    }
    this.backend = backend;
    this.settings = backend.initialSettings;
    if (this.window !== null) await backend.request({ type: "app.bootstrap" });
  }

  /**
   * Releases the IPC handler and disposes the backend resources.
   *
   * @returns Promise resolved once cleanup is complete.
   */
  async dispose(): Promise<void> {
    if (this.isDisposed) {
      return;
    }

    this.isDisposed = true;
    ipcMain.removeHandler("opencodex:request");
    ipcMain.off("opencodex:performance-sample", this.handlePerformanceSample);
    ipcMain.off("opencodex:application-activity", this.handleApplicationActivity);
    ipcMain.off("opencodex:application-close-response", this.handleApplicationCloseResponse);
    this.window = null;
    this.appUpdateService.dispose();
    this.desktopNotificationService.dispose();
    this.performanceMonitoringService.dispose();
    const results = await Promise.allSettled([
      this.dictation?.local.dispose(),
      this.discordPresenceService.dispose(),
      this.backend.dispose()
    ]);

    results.forEach((result) => {
      if (result.status === "rejected") {
        this.logger(`cleanup task failed during shutdown: ${String(result.reason)}`);
      }
    });
  }

  /** Delivers backend events and content-free timing samples to desktop consumers. */
  handleBackendNotice(notice: DaemonApplicationNotice): void {
    if (this.isDisposed) return;
    switch (notice.type) {
      case "event":
        if (notice.event.type === "app.bootstrap") this.settings = notice.event.settings;
        this.emit(notice.event);
        break;
      case "codex.received":
        this.performanceMonitoringService.recordCodexNotification(notice.method, notice.bytes);
        break;
      case "codex.processed":
        this.performanceMonitoringService.recordCodexNotificationProcessing(notice.durationMs);
        break;
      case "liveCache.processed":
        this.performanceMonitoringService.recordLiveCacheNotification(notice.method, notice.durationMs);
    }
  }

  /** Releases renderer-local resources and asks the backend to revoke its capabilities. */
  private resetRenderer(): void {
    void Promise.allSettled([this.dictation?.local.dispose(), this.backend.resetRenderer()]);
  }

  /**
   * Forwards a backend event to the attached renderer window when available.
   *
   * @param event Backend event to send to the renderer process.
   * @returns Nothing.
   */
  private emit(event: OpenCodexEvent): void {
    if (this.isDisposed) {
      return;
    }

    this.discordPresenceService.handleEvent(event);
    this.performanceMonitoringService?.recordBackendEvent(event);
    this.desktopNotificationService.handleEvent(event);
    const window = this.window;

    if (window === null || window.isDestroyed() || window.webContents.isDestroyed()) {
      return;
    }

    window.webContents.send("opencodex:event", event);
  }

  /**
   * Restores and focuses the renderer window after a notification interaction.
   */
  private focusWindow(): void {
    const window = this.window;

    if (window === null || window.isDestroyed() || window.webContents.isDestroyed()) {
      return;
    }

    if (window.isMinimized()) {
      window.restore();
    }

    if (!window.isVisible()) {
      window.show();
    }

    window.focus();
  }

  /**
   * Accepts validated aggregate renderer metrics from the attached window.
   *
   * @param event Electron IPC event carrying the sample.
   * @param value Untrusted renderer payload.
   */
  private readonly handlePerformanceSample = (event: IpcMainEvent, value: unknown): void => {
    const window = this.window;

    if (window === null || event.sender.id !== window.webContents.id) {
      return;
    }

    const sample = readRendererPerformanceSample(value);

    if (sample !== null) {
      this.performanceMonitoringService.recordRendererSample(sample);
    }
  };

  /**
   * Accepts the renderer's content-free application activity state.
   *
   * @param event Electron IPC event carrying the state.
   * @param value Untrusted renderer payload.
   */
  private readonly handleApplicationActivity = (
    event: IpcMainEvent,
    value: unknown
  ): void => {
    const window = this.window;

    if (window === null || event.sender.id !== window.webContents.id) {
      return;
    }

    const state = readRendererActivityState(value);

    if (state !== null) {
      this.pendingProjectActivity = state.hasPendingProjectActivity;
    }
  };

  /**
   * Accepts a validated renderer answer to an application-close request.
   *
   * @param event Electron IPC event carrying the response.
   * @param value Untrusted renderer payload.
   */
  private readonly handleApplicationCloseResponse = (
    event: IpcMainEvent,
    value: unknown
  ): void => {
    const window = this.window;

    if (window === null || event.sender.id !== window.webContents.id) {
      return;
    }

    if (typeof value === "boolean") {
      this.onApplicationCloseResponse(value);
    }
  };

  /**
   * Opens renderer DevTools when developer mode is explicitly enabled.
   *
   * @returns Confirmation payload.
   */
  private openDeveloperTools(): { ok: true } {
    if (!this.settings.developerMode) {
      throw new Error("Developer mode is disabled.");
    }

    this.window?.webContents.openDevTools({ mode: "detach" });
    return { ok: true };
  }

  /**
   * Closes renderer DevTools when developer mode has been disabled.
   *
   * @param settings Effective settings after an update.
   * @returns Nothing.
   */
  private closeDeveloperToolsWhenDisabled(settings: OpenCodexSettings): void {
    if (settings.developerMode) {
      return;
    }

    this.window?.webContents.closeDevTools();
  }
}

/** Returns whether this packaged process has a supported auto-update path. */
function isAutomaticUpdateSupported(): boolean {
  if (!app.isPackaged) {
    return false;
  }

  if (process.platform !== "win32") {
    return true;
  }

  return process.env.PORTABLE_EXECUTABLE_FILE === undefined &&
    process.env.PORTABLE_EXECUTABLE_DIR === undefined;
}

/**
 * Reads process metrics at a low frequency for diagnostic snapshots.
 *
 * @returns Content-free CPU and working-set metrics by Electron process type.
 */
function readProcessMetrics(): OpenCodexProcessPerformanceMetric[] {
  return app.getAppMetrics().map((metric) => ({
    type: metric.type,
    cpuPercent: metric.cpu.percentCPUUsage,
    workingSetSizeKb: metric.memory.workingSetSize
  }));
}
