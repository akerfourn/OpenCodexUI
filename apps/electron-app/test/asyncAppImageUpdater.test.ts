import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { AppAdapter } from "electron-updater/out/AppAdapter.js";
import { AsyncAppImageUpdater } from "../src/main/asyncAppImageUpdater.js";
import { installAppImage } from "../src/main/installAppImage.js";

const native = vi.hoisted(() => ({ emit: vi.fn(), relaunch: vi.fn(), execFile: vi.fn() }));
vi.mock("electron", () => ({ app: { relaunch: native.relaunch }, autoUpdater: { emit: native.emit } }));
vi.mock("node:child_process", () => ({ execFile: native.execFile }));
vi.mock("../src/main/installAppImage.js", () => ({ installAppImage: vi.fn() }));

/** Supplies verified download metadata without network access. */
class TestUpdater extends AsyncAppImageUpdater {
  /** Replaces only the download state, preserving the real upstream install guard. */
  constructor(app: AppAdapter) {
    super(null, app);
    this.downloadedUpdateHelper = { file: "/cache/new.AppImage", downloadedFileInfo: {} } as never;
    this.autoInstallOnAppQuit = false;
    this.logger = null;
  }
}

/** Isolates process effects while exercising the real updater lifecycle. */
function fixture() {
  const app = { version: "1.14.0", name: "OpenCodexUI", quit: vi.fn() };
  const updater = new TestUpdater(app as unknown as AppAdapter);
  const error = vi.fn();
  updater.on("error", error);
  return { updater, app, error };
}

/** Flushes the short promise chain without timers or launching processes. */
async function flush(): Promise<void> {
  for (let i = 0; i < 8; i += 1) await Promise.resolve();
}

describe("asynchronous AppImage updater", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vi.stubEnv("APPIMAGE", "/apps/old.AppImage");
  });
  afterEach(() => vi.unstubAllEnvs());

  it("should schedule one relaunch after replacement and quit to release the instance lock", async () => {
    vi.stubEnv("APPIMAGE_SILENT_INSTALL", "original");
    native.relaunch.mockImplementation(() => {
      expect(process.env.APPIMAGE_SILENT_INSTALL).toBe("true");
      return true;
    });
    let complete!: (file: string) => void;
    vi.mocked(installAppImage).mockReturnValue(new Promise<string>((resolve) => { complete = resolve; }));
    const { updater, app } = fixture();
    const renamed = vi.fn();
    updater.on("appimage-filename-updated", renamed);
    updater.quitAndInstall(false, true);
    updater.quitAndInstall(false, true);
    expect(installAppImage).toHaveBeenCalledOnce();
    expect(native.relaunch).not.toHaveBeenCalled();
    expect(app.quit).not.toHaveBeenCalled();
    complete("/apps/new.AppImage");
    await flush();
    expect(renamed).toHaveBeenCalledWith("/apps/new.AppImage");
    expect(native.relaunch).toHaveBeenCalledOnce();
    expect(native.relaunch).toHaveBeenCalledWith({ execPath: "/apps/new.AppImage", args: process.argv.slice(1) });
    expect(process.env.APPIMAGE_SILENT_INSTALL).toBe("original");
    expect(native.emit).toHaveBeenCalledWith("before-quit-for-update");
    expect(app.quit).toHaveBeenCalledOnce();
    expect(native.relaunch.mock.invocationCallOrder[0]).toBeLessThan(app.quit.mock.invocationCallOrder[0]!);
  });

  it("should keep the application open after replacement fails and allow retry", async () => {
    vi.mocked(installAppImage).mockRejectedValueOnce(new Error("Disk full"));
    vi.mocked(installAppImage).mockResolvedValueOnce("/apps/new.AppImage");
    const { updater, app, error } = fixture();
    updater.quitAndInstall(false, true);
    await flush();
    expect(error.mock.calls[0]?.[0]).toMatchObject({ message: "Disk full" });
    expect(app.quit).not.toHaveBeenCalled();
    updater.quitAndInstall(false, true);
    await flush();
    expect(app.quit).toHaveBeenCalledOnce();
  });

  it("should report a refused relaunch without quitting", async () => {
    vi.mocked(installAppImage).mockResolvedValue("/apps/new.AppImage");
    native.relaunch.mockReturnValue(false);
    const { updater, app, error } = fixture();
    updater.quitAndInstall(false, true);
    await flush();
    expect(error.mock.calls[0]?.[0]).toMatchObject({ message: "Unable to schedule the updated AppImage restart." });
    expect(app.quit).not.toHaveBeenCalled();
    expect(native.emit).not.toHaveBeenCalled();
  });

  it("should await asynchronous integration when restarting is disabled", async () => {
    vi.mocked(installAppImage).mockResolvedValue("/apps/new.AppImage");
    const { updater, app } = fixture();
    updater.quitAndInstall(true, false);
    await flush();
    expect(native.relaunch).not.toHaveBeenCalled();
    expect(native.execFile).toHaveBeenCalledWith("/apps/new.AppImage", [], {
      env: expect.objectContaining({ APPIMAGE_EXIT_AFTER_INSTALL: "true" }),
    }, expect.any(Function));
    expect(app.quit).not.toHaveBeenCalled();
    const callback = native.execFile.mock.calls[0]![3];
    callback(null, "", "");
    await flush();
    expect(app.quit).toHaveBeenCalledOnce();
  });
});
