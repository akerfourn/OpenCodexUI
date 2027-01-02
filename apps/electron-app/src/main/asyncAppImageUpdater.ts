import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { app, autoUpdater as nativeAutoUpdater } from "electron";
import { AppImageUpdater } from "electron-updater";
import type { InstallOptions } from "electron-updater/out/BaseUpdater.js";
import { installAppImage } from "./installAppImage.js";

const execFileAsync = promisify(execFile);

/** Schedules the replacement after this process releases its single-instance lock. */
function relaunchAppImage(file: string): void {
  const previous = process.env.APPIMAGE_SILENT_INSTALL;
  process.env.APPIMAGE_SILENT_INSTALL = "true";
  try {
    // Electron 32 returns false when its native relaunch helper fails to start.
    const scheduled: unknown = app.relaunch({ execPath: file, args: process.argv.slice(1) });
    if (scheduled === false) {
      throw new Error("Unable to schedule the updated AppImage restart.");
    }
  } finally {
    if (previous === undefined) {
      delete process.env.APPIMAGE_SILENT_INSTALL;
    } else {
      process.env.APPIMAGE_SILENT_INSTALL = previous;
    }
  }
}

/** Retains upstream download verification while making every installation I/O asynchronous. */
export class AsyncAppImageUpdater extends AppImageUpdater {
  /** Prevents concurrent replacements until installation and restart have completed. */
  private isInstalling = false;

  /** Keeps Electron running until the asynchronous replacement has succeeded. */
  protected override doInstall(options: InstallOptions): boolean {
    if (this.isInstalling) return false;
    const currentPath = process.env.APPIMAGE;
    const installerPath = this.installerPath;
    if (currentPath === undefined || currentPath.length === 0 || installerPath === null) {
      this.dispatchError(new Error("The current AppImage or downloaded update is unavailable."));
      return false;
    }
    this.isInstalling = true;
    void this.installAndRestart(installerPath, currentPath, options);
    return false;
  }

  /** Reports replacement and launch failures without closing the running application. */
  private async installAndRestart(
    installerPath: string,
    currentPath: string,
    options: InstallOptions,
  ): Promise<void> {
    try {
      const destination = await installAppImage(installerPath, currentPath);
      if (destination !== currentPath) this.emit("appimage-filename-updated", destination);
      if (options.isForceRunAfter) {
        relaunchAppImage(destination);
      } else {
        await execFileAsync(destination, [], {
          env: { ...process.env, APPIMAGE_SILENT_INSTALL: "true", APPIMAGE_EXIT_AFTER_INSTALL: "true" },
        });
      }
      nativeAutoUpdater.emit("before-quit-for-update");
      this.app.quit();
    } catch (error) {
      this.isInstalling = false;
      this.dispatchError(error instanceof Error ? error : new Error(String(error)));
    }
  }
}
