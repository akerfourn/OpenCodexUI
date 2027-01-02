/**
 * Boots the Electron main process and connects the application window to the backend bridge.
 */
import path from "node:path";
import { existsSync } from "node:fs";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { pathToFileURL } from "node:url";

import { app, autoUpdater, BrowserWindow, dialog, Menu } from "electron";

import type {
  DaemonApplicationOpen,
  OpenCodexBackendMode,
  OpenCodexCommitPrompt,
  OpenCodexDictationModelState,
  OpenCodexEmojiCatalogOverrides,
  OpenCodexLanguage,
  OpenCodexSettings
} from "@open-codex-ui/opencodex-protocol";

import { createWindow } from "./createWindow.js";
import { buildAppCloseConfirmationOptions } from "./appCloseConfirmation.js";
import {
  resolveContextMenuLanguage,
  type ContextMenuLanguage
} from "./contextMenuLocale.js";
import { setContextMenuLanguage } from "./contextMenu.js";
import { ElectronBridgeServer } from "./electronBridgeServer.js";
import { handleDesktopHostRequest } from "./backend/desktopHostRequests.js";
import { openDesktopBackend } from "./backend/openDesktopBackend.js";
import { BackendPreferences } from "./backend/BackendPreferences.js";
import type { DesktopBackend, DesktopBackendOptions } from "./backend/DesktopBackend.js";
import { resolveDebugAdapterPath } from "./debugAdapterPath.js";
import { resolveCommitPromptPath } from "./commitPromptPaths.js";
import { resolveDictationRuntimePath } from "./dictation/resolveDictationRuntimePath.js";

let bridgeServer: ElectronBridgeServer | null = null;
let mainWindow: BrowserWindow | null = null;
let usageHistoryWindow: BrowserWindow | null = null;
let contextMenuLanguage: ContextMenuLanguage = "fr";
let isDisposing = false;
let isDisposed = false;
let isCloseConfirmationOpen = false;
let isApplicationUpdateInstallInProgress = false;
/** Only the native updater may close the application during installation. */
let isApplicationUpdateRestartReady = false;

const SHUTDOWN_RENDER_DELAY_MS = 100;
const SHUTDOWN_CLEANUP_TIMEOUT_MS = 5_000;

app.setName("OpenCodexUI");
app.setAppUserModelId("io.opencodexui.app");

/**
 * Starts the Electron application once the runtime is ready.
 *
 * @returns Promise resolved after the main window and bridge are initialized.
 */
async function main(): Promise<void> {
  const checkStandalone = process.argv.includes("--check-rust-daemon-standalone");
  if (checkStandalone || process.argv.includes("--check-rust-daemon")) {
    await app.whenReady();
    await checkRustDaemon(checkStandalone);
    app.exit(0);
    return;
  }

  if (!app.requestSingleInstanceLock()) {
    app.exit(0);
    return;
  }
  app.on("second-instance", () => bridgeServer?.focusWindow());

  await app.whenReady();
  Menu.setApplicationMenu(null);

  const projectPath = resolveProjectPath();
  const userDataPath = app.getPath("userData");
  const appVersion = app.getVersion();
  const backendPreferences = await BackendPreferences.open(userDataPath, process.env.OPENCODEX_BACKEND);
  const mode = backendPreferences.runningBackend;
  const devServerUrl = process.env.VITE_DEV_SERVER_URL ?? null;
  if (!app.isPackaged && devServerUrl !== null && mode !== "legacy") {
    await prepareDevRustDaemon();
  }
  const openBackend = () => openDesktopBackend(mode, resolveRustDaemonPath(), {
    open: applicationOpen(userDataPath, appVersion, projectPath),
    host: (request) => handleDesktopHostRequest(request, mainWindow),
    notice: (notice) => bridgeServer?.handleBackendNotice(notice)
  });
  const backend = await openBackend();
  console.info(`[OpenCodexUI] Application backend=${mode}`);
  const iconPath = resolveWindowIconPath();
  contextMenuLanguage = resolveContextMenuLanguage(backend.initialSettings.language, app.getLocale());

  bridgeServer = new ElectronBridgeServer({
    backend,
    backendPreferences,
    appVersion,
    userDataPath,
    onSettingsUpdated: (nextSettings) => {
      applyContextMenuLanguage(nextSettings.language);
    },
    onApplicationCloseResponse: handleApplicationCloseResponse,
    onApplicationUpdateInstallStateChanged: (installing) => {
      isApplicationUpdateInstallInProgress = installing;
      isApplicationUpdateRestartReady = false;
    },
    reopenBackend: mode === "legacy" ? undefined : openBackend,
    openUsageHistory: (sourceId) => {
      openUsageHistoryWindow({
        sourceId,
        preloadPath: path.join(__dirname, "preload.cjs"),
        rendererPath: path.join(__dirname, "..", "renderer"),
        devServerUrl,
        iconPath
      });
    }
  });
  const window = createWindow({
    preloadPath: path.join(__dirname, "preload.cjs"),
    rendererPath: path.join(__dirname, "..", "renderer"),
    devServerUrl,
    iconPath,
    contextMenuLanguage
  });
  attachMainWindow(window);
  bridgeServer.attachWindow(window);
  bridgeServer.register();
  bridgeServer.startApplicationUpdates();

  app.on("activate", () => {
    if (mainWindow !== null && !mainWindow.isDestroyed()) {
      bridgeServer?.focusWindow();
      return;
    }

    const nextWindow = createWindow({
      preloadPath: path.join(__dirname, "preload.cjs"),
      rendererPath: path.join(__dirname, "..", "renderer"),
      devServerUrl,
      iconPath,
      contextMenuLanguage
    });
    attachMainWindow(nextWindow);
    bridgeServer?.attachWindow(nextWindow);
  });
}

app.on("window-all-closed", () => {
  if (process.platform !== "darwin") {
    void disposeAndExit(0);
  }
});

autoUpdater.on("before-quit-for-update", () => {
  isApplicationUpdateRestartReady = true;
});

app.on("before-quit", (event) => {
  if (isApplicationUpdateInstallInProgress && !isApplicationUpdateRestartReady) {
    event.preventDefault();
    return;
  }
  if (isDisposed || isDisposing || isApplicationUpdateRestartReady) {
    return;
  }

  event.preventDefault();
  void requestApplicationClose(mainWindow);
});

process.once("SIGTERM", () => {
  void disposeAndExit(0);
});

process.once("SIGINT", () => {
  void disposeAndExit(0);
});

void main().catch((error: unknown) => {
  console.error(`[OpenCodexUI] startup failed: ${String(error)}`);
  void disposeAndExit(1);
});

/** Supplies resources and data paths without opening them in the Electron shell. */
function applicationOpen(userDataPath: string, appVersion: string, projectPath: string | null): DaemonApplicationOpen {
  return {
    protocolVersion: 1, projectPath, userDataPath, appVersion,
    locale: new Intl.Collator().resolvedOptions().locale,
    debugAdapterPath: resolveDebugAdapterPath(app.isPackaged, process.resourcesPath, app.getAppPath(), process.cwd()),
    debugAdapterExecutable: process.execPath,
    debugAdapterElectron: true,
    dictationRuntimePath: resolveDictationRuntimePath(app.getAppPath()),
    defaultCommitPromptPath: resolveCommitPromptPath("prompt-commit.default.md", process.resourcesPath, process.cwd()),
    generationCommitPromptPath: resolveCommitPromptPath("prompt-commit.generation.md", process.resourcesPath, process.cwd())
  };
}

/** Builds the daemon only for a development launch that uses it. */
async function prepareDevRustDaemon(): Promise<void> {
  const script = pathToFileURL(path.resolve(__dirname, "../../scripts/build-daemon.mjs")).href;
  const { buildRustDaemon, buildSourceFiles, stageSourceFiles } = await import(script) as {
    buildRustDaemon(): Promise<void>;
    buildSourceFiles(platform: string): Promise<void>;
    stageSourceFiles(): Promise<void>;
  };
  await buildRustDaemon();
  if (process.platform === "win32" && (process.arch === "x64" || process.arch === "arm64")) {
    await buildSourceFiles(`win32-${process.arch}`);
  }
  await stageSourceFiles();
}

/** Resolves the packaged or development daemon executable. */
function resolveRustDaemonPath(): string {
  const resources = app.isPackaged
    ? path.join(process.resourcesPath, "daemon")
    : path.join(__dirname, "..", "..", "build", "daemon", "dev");
  const filename = process.platform === "win32" ? "opencodex-daemon.exe" : "opencodex-daemon";
  return path.join(resources, filename);
}

/** Checks the default Node.js startup and both opt-in daemon modes. */
async function checkRustDaemon(standalone: boolean): Promise<void> {
  if (standalone) {
    await checkPackagedBackend("rust");
  } else {
    await checkPackagedBackend("legacy");
    await checkPackagedBackend("daemon");
  }
  console.info("[OpenCodexUI] Rust daemon IPC and shutdown verified");
}

/** Exercises one startup mode and its configured services using a fresh temporary profile. */
async function checkPackagedBackend(expected: OpenCodexBackendMode): Promise<void> {
  const directory = await mkdtemp(path.join(tmpdir(), "opencodex-daemon-check-"));
  try {
    const daemonPath = resolveRustDaemonPath();
    const options: DesktopBackendOptions = {
      open: applicationOpen(directory, app.getVersion(), null),
      host: () => { throw new Error("Unexpected desktop host action during the backend check."); },
      notice: () => undefined
    };
    const preferences = await BackendPreferences.open(directory, expected === "daemon" ? "daemon" : undefined);
    let mode = preferences.runningBackend;
    if (expected === "rust") {
      await preferences.set(expected);
      mode = (await BackendPreferences.open(directory, undefined)).runningBackend;
    }
    if (mode !== expected) throw new Error(`The packaged backend selection resolved to ${mode}, expected ${expected}.`);
    const backend = await openDesktopBackend(mode, daemonPath, options);
    try {
      const catalog = await backend.request({ type: "emojiCatalog.get" }) as OpenCodexEmojiCatalogOverrides;
      const tasks = await backend.request({ type: "projectTasks.list", projectId: "package-check" });
      if (catalog.schemaVersion !== 1 || !Array.isArray(tasks) || tasks.length !== 0
        || !existsSync(path.join(directory, "opencodex-cache", "opencodex-cache.sqlite"))) {
        throw new Error("The installed backend could not open its local data.");
      }
      const prompt = await backend.request({ type: "commitPrompt.get" }) as OpenCodexCommitPrompt;
      if (!prompt.isDefault || prompt.prompt.trim().length === 0 || prompt.prompt !== prompt.defaultPrompt) {
        throw new Error("The installed backend could not read the packaged commit prompt.");
      }
      if (mode === "rust") {
        await checkUnsupportedRustRequest(backend);
        const model = await backend.request({ type: "dictation.models.state" }) as OpenCodexDictationModelState;
        const runtime = options.open.dictationRuntimePath;
        if (runtime === undefined || !existsSync(runtime) || model.installedModelId !== null || model.error !== null) {
          throw new Error("The installed backend could not prepare local dictation.");
        }
      } else {
        const settings = await backend.request({
          type: "settings.update", patch: { language: "fr", workspaceRoots: [] }
        }) as OpenCodexSettings;
        if (settings.language !== "fr" || !existsSync(path.join(directory, "settings.json"))) {
          throw new Error("The installed Node.js backend could not save settings.");
        }
      }
    } finally {
      await backend.dispose();
    }
  } finally {
    await rm(directory, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
  }
}

/** Probes a desktop-owned request directly to verify the standalone daemon rejects it. */
async function checkUnsupportedRustRequest(backend: DesktopBackend): Promise<void> {
  try {
    await backend.request({ type: "app.openDevTools" });
  } catch (error) {
    if (error instanceof Error && error.message === 'Unsupported Rust backend request "app.openDevTools".') return;
    throw error;
  }
  throw new Error("The Rust backend accepted a request reserved for Electron.");
}

/**
 * Disposes backend resources before the Electron process exits.
 *
 * @param code Process exit code.
 * @returns Promise resolved once resources have been closed.
 */
async function disposeAndExit(code: number): Promise<void> {
  if (isDisposed) {
    app.exit(code);
    return;
  }

  if (isDisposing) {
    return;
  }

  isDisposing = true;

  try {
    let cleanupTimedOut = false;
    let timeoutId: ReturnType<typeof setTimeout> | undefined;
    const cleanupTimeout = new Promise<void>((resolve) => {
      timeoutId = setTimeout(() => {
        cleanupTimedOut = true;
        resolve();
      }, SHUTDOWN_CLEANUP_TIMEOUT_MS);
    });

    try {
      const results = await Promise.race([
        Promise.allSettled([bridgeServer?.dispose()]),
        cleanupTimeout
      ]);
      for (const result of results ?? []) {
        if (result.status === "rejected") {
          console.error(`[OpenCodexUI] cleanup failed during shutdown: ${String(result.reason)}`);
        }
      }
    } finally {
      if (timeoutId !== undefined) {
        clearTimeout(timeoutId);
      }
    }

    if (cleanupTimedOut) {
      console.error(
        `[OpenCodexUI] cleanup exceeded ${SHUTDOWN_CLEANUP_TIMEOUT_MS}ms; forcing exit`
      );
    }
  } catch (error) {
    console.error(`[OpenCodexUI] cleanup failed during shutdown: ${String(error)}`);
  } finally {
    isDisposed = true;
    app.exit(code);
  }
}

/**
 * Attaches lifecycle handlers to the main application window.
 *
 * @param window Main application window.
 * @returns Nothing.
 */
function attachMainWindow(window: BrowserWindow): void {
  mainWindow = window;
  window.on("close", (event) => {
    if (isApplicationUpdateInstallInProgress && !isApplicationUpdateRestartReady) {
      event.preventDefault();
      return;
    }
    if (isDisposed || isDisposing || isApplicationUpdateRestartReady) {
      return;
    }

    event.preventDefault();
    void requestApplicationClose(window);
  });
  window.on("closed", () => {
    if (mainWindow === window) {
      mainWindow = null;
    }
  });
}

/**
 * Starts one guarded, localized application-close confirmation.
 *
 * @param window Window used as the native dialog parent, when available.
 * @returns Nothing.
 */
async function requestApplicationClose(window: BrowserWindow | null): Promise<void> {
  if (isDisposed || isDisposing || isCloseConfirmationOpen) {
    return;
  }

  if (window === null || window.isDestroyed()) {
    void disposeAndExit(0);
    return;
  }

  isCloseConfirmationOpen = true;
  const closeRequest = await bridgeServer?.readCloseActivity() ?? {
    hasActiveTurns: false, hasPendingProjectActivity: false
  };
  if (isDisposing || isDisposed) return;
  if (window.isDestroyed()) {
    void disposeAndExit(0);
    return;
  }

  if (bridgeServer?.emitApplicationCloseRequested(closeRequest) === true) {
    return;
  }

  showNativeCloseConfirmation(window, closeRequest.hasActiveTurns, closeRequest.hasPendingProjectActivity);
}

/** Handles the renderer's answer to the custom close confirmation dialog. */
function handleApplicationCloseResponse(shouldClose: boolean): void {
  if (!isCloseConfirmationOpen) {
    return;
  }

  if (!shouldClose) {
    isCloseConfirmationOpen = false;
    return;
  }

  void completeApplicationClose()
    .catch((error: unknown) => {
      console.error(`[OpenCodexUI] close confirmation failed: ${String(error)}`);
    })
    .finally(() => {
      isCloseConfirmationOpen = false;
    });
}

/** Shows the native dialog used only when the renderer cannot answer. */
function showNativeCloseConfirmation(
  window: BrowserWindow,
  hasActiveTurns: boolean,
  hasPendingProjectActivity: boolean
): void {
  const options = buildAppCloseConfirmationOptions(
    contextMenuLanguage,
    hasActiveTurns,
    hasPendingProjectActivity
  );

  void dialog.showMessageBox(window, options)
    .then(async (result) => {
      if (result.response === 0) {
        await completeApplicationClose();
      }
    })
    .catch((error: unknown) => {
      console.error(`[OpenCodexUI] close confirmation failed: ${String(error)}`);
    })
    .finally(() => {
      isCloseConfirmationOpen = false;
    });
}

/** Starts the common renderer shutdown transition after confirmation. */
async function completeApplicationClose(): Promise<void> {
  bridgeServer?.emitShutdownStarted();
  await waitForShutdownRender();
  await disposeAndExit(0);
}

/**
 * Gives the renderer one paint opportunity for the shutdown state.
 *
 * @returns Promise resolved after the short render grace period.
 */
function waitForShutdownRender(): Promise<void> {
  return new Promise((resolve) => {
    setTimeout(resolve, SHUTDOWN_RENDER_DELAY_MS);
  });
}

/**
 * Resolves the explicitly configured project path associated with the current
 * Electron session.
 *
 * @returns Project path from the environment, or `null` when none is provided.
 */
function resolveProjectPath(): string | null {
  return process.env.OPENCODEX_PROJECT_PATH ?? null;
}

/**
 * Opens or focuses the dedicated usage history window.
 *
 * @param options Renderer paths and source selected by the user.
 * @returns Nothing.
 */
function openUsageHistoryWindow(options: {
  sourceId: string;
  preloadPath: string;
  rendererPath: string;
  devServerUrl: string | null;
  iconPath: string | null;
}): void {
  if (usageHistoryWindow !== null && !usageHistoryWindow.isDestroyed()) {
    if (usageHistoryWindow.isMinimized()) {
      usageHistoryWindow.restore();
    }
    usageHistoryWindow.show();
    usageHistoryWindow.focus();
    return;
  }

  const window = createWindow({
    preloadPath: options.preloadPath,
    rendererPath: options.rendererPath,
    devServerUrl: options.devServerUrl,
    iconPath: options.iconPath,
    contextMenuLanguage,
    windowKind: "usage-history",
    rendererQuery: {
      view: "usage-history",
      sourceId: options.sourceId
    }
  });
  usageHistoryWindow = window;
  window.on("closed", () => {
    if (usageHistoryWindow === window) {
      usageHistoryWindow = null;
    }
  });
}

/**
 * Applies a changed application language to all currently open windows.
 *
 * @param language Persisted OpenCodexUI language setting.
 * @returns Nothing.
 */
function applyContextMenuLanguage(language: OpenCodexLanguage): void {
  contextMenuLanguage = resolveContextMenuLanguage(language, app.getLocale());
  updateWindowContextMenuLanguage(mainWindow);
  updateWindowContextMenuLanguage(usageHistoryWindow);
}

/**
 * Updates one window when it has a registered native context menu.
 *
 * @param window Window to update, or null when it is closed.
 * @returns Nothing.
 */
function updateWindowContextMenuLanguage(window: BrowserWindow | null): void {
  if (window === null || window.isDestroyed()) {
    return;
  }

  setContextMenuLanguage(window, contextMenuLanguage);
}

/**
 * Resolves the generated PNG icon used for the runtime window when available.
 *
 * @returns Absolute icon path when the generated icon exists, otherwise null.
 */
function resolveWindowIconPath(): string | null {
  const iconFileName = process.platform === "win32" ? "icon.ico" : "icon.png";
  const iconCandidates = [
    path.join(process.resourcesPath, iconFileName),
    path.join(__dirname, "..", "..", "build", iconFileName)
  ];

  for (const iconPath of iconCandidates) {
    if (existsSync(iconPath)) {
      return iconPath;
    }
  }

  return null;
}
