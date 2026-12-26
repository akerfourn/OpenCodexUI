import { mkdtemp, mkdir, realpath, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { OpenCodexVisualizationRequest } from "@open-codex-ui/opencodex-protocol";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { WorkspaceFilesService } from "../src/backend/files/WorkspaceFilesService";

const request: OpenCodexVisualizationRequest = {
  type: "chatVisualizations.resolve",
  sourceId: "local",
  threadId: "018cc251-f400-7000-8000-000000000001",
  date: "2024/01/01",
  path: "chart.html",
  includeContent: true
};
const html = "<p>Chart</p>";
let home: string;
let directory: string;

beforeEach(async () => {
  home = await realpath(await mkdtemp(join(tmpdir(), "opencodex-chat-visualization-")));
  directory = join(home, "visualizations", request.date, request.threadId);
  await mkdir(directory, { recursive: true });
});

afterEach(async () => {
  await rm(home, { recursive: true, force: true });
});

/** Provides the filesystem home returned by the explicitly selected Codex app-server. */
function createService(): WorkspaceFilesService {
  return new WorkspaceFilesService(null, {
    resolveRequestedSource: vi.fn().mockResolvedValue({ id: request.sourceId, kind: "local" })
  }, {
    ensureClient: vi.fn().mockResolvedValue({ getCodexHome: vi.fn().mockResolvedValue(home) })
  });
}

describe("Codex thread visualizations", () => {
  it("should use the thread's HTML path for previews and for links", async () => {
    const path = join(directory, request.path);
    await writeFile(path, html);
    const service = createService();

    await expect(service.resolveVisualization(request)).resolves.toEqual({
      ok: true, value: { path, content: html }
    });
    await expect(service.resolveVisualization({ ...request, path, includeContent: false })).resolves.toEqual({
      ok: true, value: { path }
    });
  });

  it("should reject thread references that point outside their dedicated directory", async () => {
    const path = join(home, "other.html");
    await writeFile(path, html);
    const service = createService();

    await expect(service.resolveVisualization({ ...request, path })).resolves.toMatchObject({
      ok: false, code: "invalidPath"
    });
    await expect(service.resolveVisualization({ ...request, path: "../other.html" })).resolves.toMatchObject({
      ok: false, code: "invalidPath"
    });
  });

  it.skipIf(process.platform === "win32")("should refuse a link to HTML outside the thread", async () => {
    const path = join(home, "other.html");
    await writeFile(path, html);
    await symlink(path, join(directory, request.path));

    await expect(createService().resolveVisualization(request)).resolves.toMatchObject({
      ok: false, code: "accessDenied"
    });
  });
});
