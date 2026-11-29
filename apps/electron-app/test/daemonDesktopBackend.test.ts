import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import type { OpenCodexRequest } from "@open-codex-ui/opencodex-protocol";
import { describe, expect, it, vi } from "vitest";
import { ApplicationPipe } from "../src/main/backend/ApplicationPipe.js";
import { DaemonDesktopBackend } from "../src/main/backend/DaemonDesktopBackend.js";
import { defaultSettings } from "../src/main/settingsStore.js";

const spawn = vi.hoisted(() => vi.fn());
vi.mock("node:child_process", () => ({ spawn }));

const openPreview: OpenCodexRequest = {
  type: "filePreview.open",
  target: { sourceId: "source", projectId: "project", workspaceId: "workspace", workspacePath: "/workspace", path: "index.html" },
  content: "<p>Preview</p>"
};
const session = { id: "capability", url: "http://127.0.0.1:8300/capability/index.html" };

/** Runs the desktop client against a pipe peer with scripted backend operations. */
async function startBackend(request: (method: string, params: unknown) => unknown) {
  const child = Object.assign(new EventEmitter(), { stdin: new PassThrough(), stdout: new PassThrough() });
  const daemon = new ApplicationPipe(child.stdin, child.stdout, {
    request(method, params) {
      return method === "open" ? defaultSettings : request(method, params);
    }
  });
  void daemon.closed.then(() => {
    child.stdout.end();
    child.emit("close", 0, null);
  });
  spawn.mockReturnValueOnce(child);
  return await DaemonDesktopBackend.start("daemon", "worker", {
    open: { protocolVersion: 1, userDataPath: "/profile", projectPath: null, appVersion: "test",
      debugAdapterPath: "/debug", defaultCommitPromptPath: "/prompt", generationCommitPromptPath: "/generation" },
    host: vi.fn(), notice: vi.fn()
  });
}

describe("daemon desktop preview capabilities", () => {
  it("should allow navigation only to an issued capability and revoke it before sending close", async () => {
    const request = vi.fn(() => session);
    const backend = await startBackend(request);
    try {
      expect(backend.isFilePreviewUrl(session.url)).toBe(false);
      await backend.request(openPreview);
      expect(backend.isFilePreviewUrl(session.url)).toBe(true);
      expect(backend.isFilePreviewUrl(session.url.replace(":8300", ":8400"))).toBe(false);

      const closed = backend.request({ type: "filePreview.close", id: session.id });
      expect(backend.isFilePreviewUrl(session.url)).toBe(false);
      await closed;
    } finally {
      await backend.dispose();
    }
  });

  it("should close a preview returned after the renderer was replaced", async () => {
    let release!: (result: typeof session) => void;
    const preview = new Promise<typeof session>(resolve => { release = resolve; });
    const request = vi.fn((method: string, params: unknown) => {
      if (method === "request" && (params as OpenCodexRequest).type === "filePreview.open") return preview;
    });
    const backend = await startBackend(request);
    try {
      const opening = backend.request(openPreview);
      await backend.resetRenderer();
      release(session);

      await expect(opening).rejects.toThrow("renderer changed");
      expect(request).toHaveBeenCalledWith("request", { type: "filePreview.close", id: session.id });
      expect(backend.isFilePreviewUrl(session.url)).toBe(false);
    } finally {
      await backend.dispose();
    }
  });
});
