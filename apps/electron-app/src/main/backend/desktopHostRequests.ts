import type { BrowserWindow } from "electron";
import type { DaemonApplicationHostRequest } from "@open-codex-ui/opencodex-protocol";
import { pickAttachmentFiles } from "../fileAttachmentPicker.js";
import { openExternalLink } from "../externalLinkOpener.js";
import { pickExecutableFile, pickProjectDirectory } from "../projectDialogPickers.js";
import { openProjectFolder, openProjectTerminal } from "../projectSystemActions.js";

/** Runs the native effects requested by the application backend on the current window. */
export async function handleDesktopHostRequest(
  request: DaemonApplicationHostRequest, window: BrowserWindow | null
): Promise<unknown> {
  switch (request.type) {
    case "openExternalLink": return await openExternalLink(request.href, request.projectPath, request.command, request.folders);
    case "openProjectFolder": return await openProjectFolder(request.path);
    case "openProjectTerminal": return await openProjectTerminal(request.path);
    case "pickProjectDirectory": return await pickProjectDirectory(window, request.mode);
    case "pickAttachmentFiles": return await pickAttachmentFiles(window);
    case "pickExecutableFile": return await pickExecutableFile(window);
    default: throw new Error("Unknown desktop host request.");
  }
}
