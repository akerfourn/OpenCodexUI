import type { OpenCodexCacheRepository } from "@open-codex-ui/opencodex-cache";
import { normalizeFileLinkGrants } from "@open-codex-ui/opencodex-protocol";
import type { OpenCodexFileRequest, OpenCodexFileResult, OpenCodexFileLinkAccess,
  OpenCodexSettings, OpenCodexImageReadRequest, OpenCodexImageSnapshot,
  OpenCodexVisualizationFile, OpenCodexVisualizationRequest } from "@open-codex-ui/opencodex-protocol";
import type { ClientPort, ProjectSourcePort } from "../runtime/runtimePorts.js";
import { requireToolWorkspace } from "../workspaces/workspaceToolContext.js";
import { runLocalFileOperation, runSourceFileOperation, type FileWorkerRequest } from "./runFileOperation.js";
import { readGitIgnoredPaths } from "../git/gitIgnoredPaths.js";
import { createRunGit } from "../git/gitCommandRunner.js";

/** Uses the normal serialized settings persistence for workspace-specific grants. */
interface FileAccessSettings {
  get(): OpenCodexSettings;
  update(patch: Partial<OpenCodexSettings>): Promise<OpenCodexSettings>;
}

/** Validates workspace identity and attaches backend-owned filesystem permissions. */
export class WorkspaceFilesService {
  /** Orders saves and permission changes so revocation waits for an ongoing write. */
  private mutations: Promise<unknown> = Promise.resolve();

  /** Captures source resolution, persisted workspace ownership and settings. */
  constructor(
    private readonly repository: OpenCodexCacheRepository | null,
    private readonly sources: Pick<ProjectSourcePort, "resolveRequestedSource">,
    private readonly clients: Pick<ClientPort, "ensureClient">,
    private readonly settings?: FileAccessSettings
  ) {}

  /** Reads only bounded image bytes, including generated artifacts outside the workspace. */
  async readImage(request: OpenCodexImageReadRequest): Promise<OpenCodexFileResult<OpenCodexImageSnapshot>> {
    try {
      if (typeof request.sourceId !== "string" || request.sourceId.trim().length === 0) {
        throw new Error("An explicit image source is required.");
      }
      const source = await this.sources.resolveRequestedSource(request.sourceId);
      const payload: OpenCodexImageReadRequest = {
        type: "images.read", sourceId: source.id, projectPath: request.projectPath, path: request.path
      };
      let result: OpenCodexFileResult<unknown>;
      if (source.kind === "local") {
        result = await runLocalFileOperation(payload);
      } else {
        result = await runSourceFileOperation(await this.clients.ensureClient(source.id), payload);
      }
      return result as OpenCodexFileResult<OpenCodexImageSnapshot>;
    } catch (error) {
      return { ok: false, code: "unavailable", details: String(error) };
    }
  }

  /** Uses the Codex home negotiated by the conversation's source. */
  async resolveVisualization(
    request: OpenCodexVisualizationRequest
  ): Promise<OpenCodexFileResult<OpenCodexVisualizationFile>> {
    try {
      if (typeof request.sourceId !== "string" || request.sourceId.trim().length === 0) {
        throw new Error("An explicit visualization source is required.");
      }
      const source = await this.sources.resolveRequestedSource(request.sourceId);
      const client = await this.clients.ensureClient(source.id);
      const payload = { ...request, codexHome: await client.getCodexHome() };
      const result = source.kind === "local"
        ? await runLocalFileOperation(payload)
        : await runSourceFileOperation(client, payload);
      return result as OpenCodexFileResult<OpenCodexVisualizationFile>;
    } catch (error) {
      return { ok: false, code: "unavailable", details: String(error) };
    }
  }

  /** Keeps reads independent while serializing writes and authorization changes. */
  async execute(request: OpenCodexFileRequest): Promise<OpenCodexFileResult<unknown>> {
    if (!["workspaceFiles.save", "workspaceFiles.setLinkAccess", "workspaceFiles.copy",
      "workspaceFiles.rename", "workspaceFiles.delete"].includes(request.type)) {
      return await this.perform(request);
    }
    const operation = this.mutations.then(() => this.perform(request));
    this.mutations = operation.catch(() => undefined);
    return await operation;
  }

  /** Validates identity before issuing an operation in the source filesystem. */
  private async perform(request: OpenCodexFileRequest): Promise<OpenCodexFileResult<unknown>> {
    const { target } = request;
    try {
      const workspace = await requireToolWorkspace(this.repository, target.workspaceId, target.projectId);
      if (workspace.sourceId !== target.sourceId || workspace.path !== target.workspacePath) {
        throw new Error("Workspace context changed. Reopen the file from its original workspace.");
      }
      const source = await this.sources.resolveRequestedSource(target.sourceId);
      if (request.type === "workspaceFiles.ignored") {
        const paths = await readGitIgnoredPaths(createRunGit(this.clients), workspace.path, source.id, request.paths);
        return { ok: true, value: paths };
      }
      const grants = normalizeFileLinkGrants(this.settings?.get().fileLinkGrants);
      const permissions = grants.filter(grant => grant.sourceId === target.sourceId &&
        grant.projectId === target.projectId && grant.workspaceId === target.workspaceId &&
        grant.workspacePath === target.workspacePath);
      /** Supplies grants from persisted settings, overwriting any injected transport field. */
      const run = async (operation: OpenCodexFileRequest): Promise<OpenCodexFileResult<unknown>> => {
        const payload: FileWorkerRequest = { ...operation, permissions };
        if (source.kind === "local") return await runLocalFileOperation(payload);
        return await runSourceFileOperation(await this.clients.ensureClient(target.sourceId), payload);
      };
      if (request.type !== "workspaceFiles.setLinkAccess") return await run(request);
      if (!this.settings) throw new Error("File permission persistence is unavailable.");
      if (!["denied", "readOnly", "readWrite"].includes(request.access)) {
        throw new Error("Invalid file access mode.");
      }
      const inspected = await run({ type: "workspaceFiles.linkAccess", target });
      if (!inspected.ok) return inspected;
      const link = inspected.value as OpenCodexFileLinkAccess;
      if (!link.external || link.destination !== request.destination) {
        return { ok: false, code: "conflict", details: "Link destination changed. Reopen access settings." };
      }
      const retained = grants.filter(grant => !permissions.includes(grant) || grant.destination !== link.destination);
      retained.push({ sourceId: target.sourceId, projectId: target.projectId, workspaceId: target.workspaceId,
        workspacePath: target.workspacePath, destination: link.destination, access: request.access });
      await this.settings.update({ fileLinkGrants: retained });
      return { ok: true, value: { ...link, access: request.access } };
    } catch (error) {
      return { ok: false, code: "unavailable", details: String(error) };
    }
  }
}
