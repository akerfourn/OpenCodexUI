import type {
  OpenCodexFileContext,
  OpenCodexFileResult,
  OpenCodexFileSnapshot,
  OpenCodexProjectWorkspace,
  OpenCodexVisualizationFile
} from "@open-codex-ui/opencodex-protocol";
import type { FileRequestPort } from "./FileDocument";
import { parseFileLink, relativeWorkspacePath } from "./fileLinkTarget";

export interface ChatVisualizationWorkspace extends Omit<OpenCodexFileContext, "workspaceId"> {
  workspaceId: string | null;
}

export type ChatVisualizationScope = "workspace" | "thread";
export type ChatVisualizationResolver = (
  path: string, scope: ChatVisualizationScope, includeContent: boolean
) => Promise<OpenCodexVisualizationFile | null>;

interface ChatVisualizationSource {
  workspace: ChatVisualizationWorkspace | null;
  sourceId: string | null;
  threadId: string | null;
}

/** Resolves workspace references and Codex-owned artifacts through their original source. */
export function createChatVisualizationResolver(
  port: FileRequestPort,
  { workspace, sourceId, threadId }: ChatVisualizationSource
): ChatVisualizationResolver {
  const readWorkspace = createChatVisualizationLoader(port, workspace);
  const date = threadId === null ? null : readVisualizationDate(threadId);

  /** Fetches HTML only for an inline preview. */
  return async function resolve(path, scope, includeContent) {
    if (scope === "workspace") {
      if (!includeContent) return { path };
      const content = await readWorkspace(path);
      return content === null ? null : { path, content };
    }

    if (sourceId === null || threadId === null || date === null) return null;
    const result = await port.request<OpenCodexFileResult<OpenCodexVisualizationFile>>({
      type: "chatVisualizations.resolve", sourceId, threadId, date, path, includeContent
    });
    return result.ok ? result.value : null;
  };
}

/** Matches Codex's UTC directory layout using the timestamp encoded in its UUIDv7. */
function readVisualizationDate(threadId: string): string | null {
  const timestamp = /^([0-9a-f]{8})-([0-9a-f]{4})-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/iu.exec(threadId);
  const high = timestamp?.[1];
  const low = timestamp?.[2];
  if (high === undefined || low === undefined) return null;
  const iso = new Date(Number.parseInt(high + low, 16)).toISOString();
  return iso.indexOf("T") === 10 ? iso.slice(0, 10).replaceAll("-", "/") : null;
}

/** Captures a conversation's workspace and lazily resolves its identity if the catalogue is still empty. */
export function createChatVisualizationLoader(
  port: FileRequestPort,
  workspace: ChatVisualizationWorkspace | null
): (path: string) => Promise<string | null> {
  let pendingWorkspaceId: Promise<string | null> | undefined;

  /** Reads standalone HTML through the source-owned workspace boundary. */
  return async function readVisualization(reference: string): Promise<string | null> {
    if (workspace === null) return null;
    const sourcePath = readVisualizationFilePath(reference);
    if (sourcePath === null) return null;
    const path = relativeWorkspacePath(sourcePath, workspace.workspacePath);
    if (path === null) return null;

    const workspaceId = workspace.workspaceId ?? await (pendingWorkspaceId ??= findWorkspaceId(port, workspace)
      .then((id) => {
        if (id === null) pendingWorkspaceId = undefined;
        return id;
      }, (error: unknown) => {
        pendingWorkspaceId = undefined;
        throw error;
      }));
    if (workspaceId === null) return null;
    const result = await port.request<OpenCodexFileResult<OpenCodexFileSnapshot>>({
      type: "workspaceFiles.read",
      target: { ...workspace, workspaceId, path }
    });
    if (!result.ok || new TextEncoder().encode(result.value.content).byteLength > 1024 * 1024) return null;
    return result.value.content;
  };
}

/** Accepts HTML file references without web schemes, control characters or line selectors. */
export function readVisualizationFilePath(reference: string): string | null {
  const location = parseFileLink(reference);
  if (location === null || location.line !== undefined || !/\.html?$/iu.test(location.path)
    || /[\u0000-\u001f\u007f]/u.test(reference) || /[\u0000-\u001f\u007f]/u.test(location.path)) return null;
  return location.path;
}

/** Finds the registered workspace without assuming the chat belongs to the active selection. */
async function findWorkspaceId(port: FileRequestPort, workspace: ChatVisualizationWorkspace): Promise<string | null> {
  const available = await port.request<OpenCodexProjectWorkspace[]>({
    type: "projectWorkspaces.list",
    projectId: workspace.projectId
  });
  const match = available.find((item) =>
    item.path === workspace.workspacePath && item.sourceId === workspace.sourceId && item.removedAt === null);
  return match?.id ?? null;
}
