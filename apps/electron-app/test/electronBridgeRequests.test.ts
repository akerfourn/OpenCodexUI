import type { BrowserWindow, IpcMainInvokeEvent } from "electron";
import type { OpenCodexRequest, OpenCodexSettings } from "@open-codex-ui/opencodex-protocol";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { UncleanBackendExitError, type DesktopBackend } from "../src/main/backend/DesktopBackend.js";

// The bridge and native dispatcher stay real; host services and the backend are effect boundaries.
const mocks = vi.hoisted(() => ({
  ipc: { on: vi.fn(), handle: vi.fn(), off: vi.fn(), removeHandler: vi.fn() },
  backend: vi.fn(),
  reportError: vi.fn(),
  activity: vi.fn(),
  updateOptions: vi.fn(),
  dictation: { handle: vi.fn(), local: { dispose: vi.fn() } },
  updates: {
    getState: vi.fn(), check: vi.fn(), download: vi.fn(), install: vi.fn(),
    setAllowPrerelease: vi.fn(), dispose: vi.fn()
  },
  discord: { reconnect: vi.fn(), setEnabled: vi.fn(), handleEvent: vi.fn(), dispose: vi.fn() },
  performance: { setSettings: vi.fn(), recordBackendEvent: vi.fn(), dispose: vi.fn() },
  notifications: { setSettings: vi.fn(), handleEvent: vi.fn(), dispose: vi.fn() }
}));

vi.mock("electron", () => ({ app: { isPackaged: false, getAppPath: () => "app" }, ipcMain: mocks.ipc }));
vi.mock("../src/main/asyncDebUpdater.js", () => ({ createNativeAppUpdater: vi.fn() }));
vi.mock("../src/main/dictation/DictationHostService.js", () => ({
  DictationHostService: vi.fn(function () { return mocks.dictation; })
}));
vi.mock("../src/main/appUpdateService.js", () => ({
  AppUpdateService: vi.fn(function (options) {
    mocks.updateOptions(options);
    return mocks.updates;
  })
}));
vi.mock("../src/main/discordPresenceService.js", () => ({
  DiscordPresenceService: vi.fn(function () { return mocks.discord; })
}));
vi.mock("../src/main/performanceMonitoringService.js", () => ({
  PerformanceMonitoringService: vi.fn(function () { return mocks.performance; })
}));
vi.mock("../src/main/desktopNotificationService.js", () => ({
  DesktopNotificationService: vi.fn(function () { return mocks.notifications; })
}));

import { ElectronBridgeServer } from "../src/main/electronBridgeServer.js";
import { defaultSettings } from "../src/main/settingsStore.js";

/** Creates an inert renderer with the identity and native actions used by the bridge. */
function createWindow(id: number) {
  const window = {
    webContents: {
      id, on: vi.fn(), send: vi.fn(), isDestroyed: () => false,
      openDevTools: vi.fn(), closeDevTools: vi.fn()
    },
    on: vi.fn(), isDestroyed: () => false,
    isMinimized: vi.fn(() => false), isVisible: vi.fn(() => true),
    restore: vi.fn(), show: vi.fn(), focus: vi.fn()
  };
  return { window: window as unknown as BrowserWindow, webContents: window.webContents };
}

/** Supplies only the transport and lifecycle operations used by the native bridge. */
function createBackend(request: DesktopBackend["request"] = mocks.backend): DesktopBackend {
  return {
    request, reportError: mocks.reportError, activity: mocks.activity,
    initialSettings: { ...defaultSettings, developerMode: true },
    dictation: { transcribe: vi.fn(), cancel: vi.fn() },
    isFilePreviewUrl: () => false, resetRenderer: vi.fn(), dispose: vi.fn()
  };
}

describe("Electron bridge request wiring", () => {
  let bridge: ElectronBridgeServer;
  let invoke: (event: IpcMainInvokeEvent, request: OpenCodexRequest) => Promise<unknown>;
  let onSettingsUpdated: ReturnType<typeof vi.fn>;
  let openUsageHistory: ReturnType<typeof vi.fn>;
  let backend: DesktopBackend;
  let reopenBackend: ReturnType<typeof vi.fn<() => Promise<DesktopBackend>>>;

  beforeEach(() => {
    vi.clearAllMocks();
    mocks.backend.mockReset();
    mocks.dictation.handle.mockReset();
    mocks.activity.mockReset();
    mocks.updates.getState.mockReturnValue({
      currentVersion: "test", isSupported: false, status: "idle", availableVersion: null,
      releaseName: null, releaseDate: null, progress: null, errorMessage: null, checkedAt: null
    });
    onSettingsUpdated = vi.fn();
    openUsageHistory = vi.fn();
    backend = createBackend();
    reopenBackend = vi.fn();
    bridge = new ElectronBridgeServer({
      backend, reopenBackend,
      backendPreferences: {
        get: () => ({ backend: "legacy", runningBackend: "rust", environmentOverride: "rust" }),
        set: async () => ({ backend: "daemon", runningBackend: "rust", environmentOverride: "rust" })
      },
      appVersion: "test", userDataPath: "unused", openUsageHistory, onSettingsUpdated,
      onApplicationCloseResponse: vi.fn(), onApplicationUpdateInstallStateChanged: vi.fn()
    });
    bridge.register();
    const registration = mocks.ipc.handle.mock.calls.find(([channel]) => channel === "opencodex:request");
    expect(registration).toBeDefined();
    invoke = registration![1];
  });

  afterEach(async () => {
    await bridge.dispose();
  });

  /** Sends a request through the handler actually registered with Electron IPC. */
  function request(payload: OpenCodexRequest, senderId = 10): Promise<unknown> {
    const event = { sender: { id: senderId } } as IpcMainInvokeEvent;
    return invoke(event, payload);
  }

  it("routes backend preferences through the host even when the running backend is different", async () => {
    await expect(request({ type: "app.backendPreferences.get" })).rejects.toThrow("main window");
    bridge.attachWindow(createWindow(10).window);
    await expect(request({ type: "app.backendPreferences.get" })).resolves.toEqual({
      backend: "legacy", runningBackend: "rust", environmentOverride: "rust"
    });
    await expect(request({ type: "app.backendPreferences.set", backend: "daemon" })).resolves.toMatchObject({
      backend: "daemon", runningBackend: "rust"
    });
    expect(mocks.backend).not.toHaveBeenCalled();
  });

  it("should honor the current main renderer after attachment, replacement and disposal", async () => {
    const payload: OpenCodexRequest = { type: "dictation.cancel", sessionId: "recording-1" };
    await expect(request(payload)).rejects.toThrow("Dictation is only available in the main window.");
    expect(mocks.dictation.handle).not.toHaveBeenCalled();

    bridge.attachWindow(createWindow(10).window);
    expect(await request(payload)).toBeUndefined();
    bridge.attachWindow(createWindow(20).window);
    await expect(request(payload, 10)).rejects.toThrow("main window");
    expect(await request(payload, 20)).toBeUndefined();
    expect(mocks.backend.mock.calls).toEqual([[payload], [payload]]);
    expect(mocks.dictation.handle).not.toHaveBeenCalled();

    await bridge.dispose();
    await expect(request(payload, 20)).rejects.toThrow("main window");
    expect(mocks.backend).toHaveBeenCalledTimes(2);
    expect(mocks.ipc.removeHandler).toHaveBeenCalledWith("opencodex:request");
  });

  it("should wire native services without forwarding their requests to the backend", async () => {
    const window = createWindow(10);
    bridge.attachWindow(window.window);
    expect(await request({ type: "app.update.check", force: true })).toBeUndefined();
    expect(mocks.updates.check).toHaveBeenCalledWith(true);
    expect(await request({ type: "discord.reconnect" })).toEqual({ ok: true });
    expect(mocks.discord.reconnect).toHaveBeenCalledTimes(1);
    expect(await request({ type: "app.openUsageHistory", sourceId: "source-2" })).toEqual({ ok: true });
    expect(openUsageHistory).toHaveBeenCalledWith("source-2");
    expect(await request({ type: "app.openDevTools" })).toEqual({ ok: true });
    expect(window.webContents.openDevTools).toHaveBeenCalledWith({ mode: "detach" });
    expect(mocks.backend).not.toHaveBeenCalled();
  });

  it("should use the effective developer mode and keep windowless behavior", async () => {
    expect(await request({ type: "app.openDevTools" })).toEqual({ ok: true });
    const window = createWindow(10);
    bridge.attachWindow(window.window);
    const patch = { developerMode: false };
    mocks.backend.mockResolvedValue({ ...defaultSettings, ...patch });
    await request({ type: "settings.update", patch });

    await expect(request({ type: "app.openDevTools" })).rejects.toThrow("Developer mode is disabled.");
    expect(window.webContents.openDevTools).not.toHaveBeenCalled();
    expect(mocks.backend).toHaveBeenCalledTimes(1);
  });

  it("should send the emoji catalog request to the application backend", async () => {
    const catalog = { schemaVersion: 1, overrides: {} };
    mocks.backend.mockResolvedValue(catalog);
    const payload: OpenCodexRequest = { type: "emojiCatalog.get" };

    expect(await request(payload)).toBe(catalog);
    expect(mocks.backend).toHaveBeenCalledWith(payload);
  });

  it("should use the daemon's live activity for the close confirmation", async () => {
    mocks.activity.mockResolvedValue({ hasActiveTurns: false, hasActiveDebugger: true });

    await expect(bridge.readCloseActivity()).resolves.toEqual({
      hasActiveTurns: false, hasPendingProjectActivity: true
    });
  });

  it("should restore and focus the existing main window when the app is activated again", () => {
    const { window } = createWindow(10);
    vi.mocked(window.isMinimized).mockReturnValue(true);
    vi.mocked(window.isVisible).mockReturnValue(false);
    bridge.attachWindow(window);

    bridge.focusWindow();

    expect(window.restore).toHaveBeenCalledOnce();
    expect(window.show).toHaveBeenCalledOnce();
    expect(window.focus).toHaveBeenCalledOnce();
  });

  it("should reopen the daemon after an installer failure and serve subsequent requests", async () => {
    bridge.attachWindow(createWindow(10).window);
    const replacement = vi.fn(async () => defaultSettings);
    reopenBackend.mockResolvedValue(createBackend(replacement));
    const [options] = mocks.updateOptions.mock.calls[0]!;

    await options.prepareInstall();
    expect(backend.dispose).toHaveBeenCalledOnce();
    expect(reopenBackend).not.toHaveBeenCalled();

    options.onInstallStateChanged(false);
    await expect(request({ type: "settings.get" })).resolves.toBe(defaultSettings);
    expect(reopenBackend).toHaveBeenCalledOnce();
    expect(replacement.mock.calls).toEqual([[{ type: "app.bootstrap" }], [{ type: "settings.get" }]]);
  });

  it("should use a fresh daemon for a retry when the old daemon exited with an error", async () => {
    bridge.attachWindow(createWindow(10).window);
    vi.mocked(backend.dispose).mockRejectedValueOnce(new UncleanBackendExitError("daemon stopped with code 1"));
    const replacement = createBackend(vi.fn().mockResolvedValue(defaultSettings));
    reopenBackend.mockResolvedValue(replacement);
    const [options] = mocks.updateOptions.mock.calls[0]!;

    await expect(options.prepareInstall()).rejects.toThrow("daemon stopped with code 1");
    options.onInstallStateChanged(false);

    await expect(request({ type: "settings.get" })).resolves.toBe(defaultSettings);
    expect(reopenBackend).toHaveBeenCalledOnce();
    await expect(options.prepareInstall()).resolves.toBeUndefined();
    expect(replacement.dispose).toHaveBeenCalledOnce();
  });

  it("should apply returned settings to every host service only after the backend finishes", async () => {
    const window = createWindow(10);
    bridge.attachWindow(window.window);
    const settings: OpenCodexSettings = {
      ...defaultSettings, developerMode: false, discordRichPresenceEnabled: false, allowPrereleaseUpdates: true
    };
    let complete!: (settings: OpenCodexSettings) => void;
    mocks.backend.mockReturnValue(new Promise<OpenCodexSettings>((resolve) => { complete = resolve; }));
    const payload: OpenCodexRequest = { type: "settings.update", patch: { developerMode: false } };
    const pending = request(payload);
    expect(mocks.backend).toHaveBeenCalledWith(payload);
    expect(onSettingsUpdated).not.toHaveBeenCalled();
    expect(mocks.notifications.setSettings).not.toHaveBeenCalled();

    complete(settings);
    expect(await pending).toBe(settings);
    expect(mocks.discord.setEnabled).toHaveBeenCalledWith(false);
    expect(mocks.performance.setSettings).toHaveBeenCalledWith(settings);
    expect(mocks.notifications.setSettings).toHaveBeenCalledWith(settings);
    expect(mocks.updates.setAllowPrerelease).toHaveBeenCalledWith(true);
    expect(window.webContents.closeDevTools).toHaveBeenCalledTimes(1);
    expect(onSettingsUpdated).toHaveBeenCalledWith(settings);
    expect(onSettingsUpdated.mock.invocationCallOrder[0])
      .toBeGreaterThan(window.webContents.closeDevTools.mock.invocationCallOrder[0]!);
  });

  it("should keep DevTools open and default prereleases to false when returned settings request it", async () => {
    const window = createWindow(10);
    bridge.attachWindow(window.window);
    const settings = { ...defaultSettings, developerMode: true, allowPrereleaseUpdates: undefined };
    mocks.backend.mockResolvedValue(settings);

    expect(await request({ type: "settings.update", patch: { developerMode: true } })).toBe(settings);
    expect(mocks.updates.setAllowPrerelease).toHaveBeenCalledWith(false);
    expect(window.webContents.closeDevTools).not.toHaveBeenCalled();
    expect(onSettingsUpdated).toHaveBeenCalledWith(settings);
  });

  it("should preserve backend responses without applying settings for other request types", async () => {
    const response = { ...defaultSettings };
    mocks.backend.mockResolvedValue(response);
    const payload: OpenCodexRequest = { type: "settings.get" };

    expect(await request(payload, 20)).toBe(response);
    expect(mocks.backend).toHaveBeenCalledWith(payload);
    expect(onSettingsUpdated).not.toHaveBeenCalled();
    expect(mocks.performance.setSettings).not.toHaveBeenCalled();
  });

  it("should leave host settings untouched when the backend returns undefined or rejects", async () => {
    const window = createWindow(10);
    bridge.attachWindow(window.window);
    const payload: OpenCodexRequest = { type: "settings.update", patch: { developerMode: false } };
    expect(await request(payload)).toBeUndefined();
    const error = new Error("Backend update failed");
    mocks.backend.mockRejectedValueOnce(error);

    await expect(request(payload)).rejects.toBe(error);
    expect(mocks.discord.setEnabled).not.toHaveBeenCalled();
    expect(mocks.performance.setSettings).not.toHaveBeenCalled();
    expect(mocks.notifications.setSettings).not.toHaveBeenCalled();
    expect(mocks.updates.setAllowPrerelease).not.toHaveBeenCalled();
    expect(window.webContents.closeDevTools).not.toHaveBeenCalled();
    expect(onSettingsUpdated).not.toHaveBeenCalled();
  });
});
