import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import type { OpenCodexRequest } from "@open-codex-ui/opencodex-protocol";
import { describe, expect, it, vi } from "vitest";
import { ApplicationPipe } from "../src/main/backend/ApplicationPipe.js";
import { UncleanBackendExitError } from "../src/main/backend/DesktopBackend.js";
import { openDesktopBackend } from "../src/main/backend/openDesktopBackend.js";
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
async function startBackend(request: (method: string, params: unknown) => unknown, shutdownExitCode = 0) {
  const child = Object.assign(new EventEmitter(), { stdin: new PassThrough(), stdout: new PassThrough() });
  const daemon = new ApplicationPipe(child.stdin, child.stdout, {
    request(method, params) {
      if (method === "open") {
        expect(params).toMatchObject({ nativeStartup: true, protocolVersion: 1 });
        return defaultSettings;
      }
      return request(method, params);
    }
  });
  void daemon.closed.then(() => {
    child.stdout.end();
    child.emit("close", shutdownExitCode, null);
  });
  spawn.mockReturnValueOnce(child);
  return await openDesktopBackend("rust", "daemon", {
    open: { protocolVersion: 1, userDataPath: "/profile", projectPath: null, appVersion: "test",
      debugAdapterPath: "/debug", defaultCommitPromptPath: "/prompt", generationCommitPromptPath: "/generation" },
    host: vi.fn(), notice: vi.fn()
  });
}

it("surfaces a Rust request failure without launching the compatibility backend", async () => {
  const initialLaunches = spawn.mock.calls.length;
  const backend = await startBackend(() => {
    throw new Error('Unsupported Rust backend request "app.openDevTools".');
  });
  try {
    await expect(backend.request({ type: "app.openDevTools" })).rejects.toThrow("Unsupported Rust backend request");
    expect(spawn).toHaveBeenCalledTimes(initialLaunches + 1);
    expect(spawn).toHaveBeenLastCalledWith("daemon", ["--app-stdio"], expect.any(Object));
  } finally {
    await backend.dispose();
  }
});

it("marks a confirmed nonzero daemon exit as a recoverable shutdown failure", async () => {
  const backend = await startBackend(() => undefined, 1);

  await expect(backend.dispose()).rejects.toThrow(UncleanBackendExitError);
  await expect(backend.dispose()).rejects.toThrow("The OpenCodexUI daemon stopped with code 1");
});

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
