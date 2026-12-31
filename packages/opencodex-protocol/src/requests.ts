import type { OpenCodexWorkspaceLockInput } from "./workspaceLocks.js";
import type { OpenCodexGitSyncRequest } from "./gitSync.js";
import type { OpenCodexFileContext } from "./files.js";
import type { OpenCodexWorkspaceWorkStatusInput } from "./workspaceWorkStatus.js";
import type { OpenCodexWorkspacePreparationInput } from "./workspacePreparation.js";
import type { OpenCodexWorkspaceMoveInput } from "./workspaceMoves.js";
import type { MessageRenderingRequest } from "./messageRendering";
import type { BrowserPermissionsRequest } from "./browserPermissions";
import type { ThreadPermissionsRequest } from "./threadPermissions";
import type { SourcePermissionsRequest } from "./sourcePermissions";
import type { SourceInstanceRequest } from "./sourceInstances";
import type { RemoteAccessRequest } from "./remoteAccess.js";
import type {
  DaemonThreadReadActiveTurnRequest,
  DaemonThreadReadPageRequest,
  DaemonThreadResumeLiveRequest
} from "./daemonThreads.js";
import type { OpenCodexDebugRequest } from "./debug";
/**
 * Declares the requests sent from the UI to the OpenCodex backend.
 */
import type {
  OpenCodexFileRequest, OpenCodexImageReadRequest, OpenCodexFilePreviewRequest, OpenCodexVisualizationRequest
} from "./files";
import type { OpenCodexCommandExecutionMode } from "./commandExecution";
import type { OpenCodexDictationInput, OpenCodexDictationSettings } from "./dictation";
import type { OpenCodexWorkspaceCreateInput } from "./workspaceCreations";
import type {
  OpenCodexApprovalDecision,
  OpenCodexCommitMessageLanguage,
  OpenCodexComposerReference,
  OpenCodexFileSearchMode,
  OpenCodexAttachment,
  OpenCodexGitDiffComparison,
  OpenCodexLogCategory,
  OpenCodexLogType,
  OpenCodexLogRetentionUnit,
  OpenCodexReasoningEffort,
  OpenCodexServiceTier,
  OpenCodexGitBranchKind,
  OpenCodexCommandRuleDecision,
  OpenCodexEmojiCatalogOverrides,
  OpenCodexProjectPreferences,
  OpenCodexSourceKind,
  OpenCodexSourceColor,
  OpenCodexSourceSettingsPatch,
  OpenCodexSettings,
  OpenCodexProjectGoalPatch,
  OpenCodexProjectGoalExecutionPatch,
  OpenCodexThreadGoalPatch,
  OpenCodexThreadGoalStatus,
  OpenCodexThreadScope,
  OpenCodexUsageHistoryAggregation
} from "./messages";
import type { OpenCodexCollaborationQuery } from "./collaboration";
import type { OpenCodexBackendMode } from "./backendPreferences.js";

/**
 * Request union sent by the renderer to the OpenCodex backend.
 *
 * Each variant is intentionally structured-clone-compatible so it can be
 * transported over Electron IPC today and other transports later.
 */
export type OpenCodexRequest =
  | OpenCodexGitSyncRequest
  | BrowserPermissionsRequest
  | ThreadPermissionsRequest
  | SourcePermissionsRequest
  | SourceInstanceRequest
  | RemoteAccessRequest
  | MessageRenderingRequest
  | OpenCodexFileRequest
  | OpenCodexFilePreviewRequest
  | OpenCodexImageReadRequest
  | OpenCodexVisualizationRequest
  | OpenCodexDebugRequest
  | { type: "dictation.models.state" }
  | { type: "dictation.models.install"; modelId: OpenCodexDictationSettings["modelId"] }
  | { type: "dictation.models.remove" }
  | { type: "dictation.models.cancel" }
  | { type: "dictation.transcribe"; input: OpenCodexDictationInput }
  | { type: "dictation.cancel"; sessionId: string }
  | { type: "app.bootstrap" }
  | { type: "app.backendPreferences.get" }
  | { type: "app.backendPreferences.set"; backend: OpenCodexBackendMode }
  | { type: "app.update.state" }
  | { type: "app.update.check"; force?: boolean }
  | { type: "app.update.download" }
  | { type: "app.update.install" }
  | { type: "app.openDevTools" }
  | { type: "app.openUsageHistory"; sourceId: string }
  | { type: "projects.list" }
  | { type: "projectWorkspaces.discover"; projectId: string; sourceId: string }
  | { type: "projectWorkspaces.rename"; projectId: string; workspaceId: string; name: string }
  | { type: "projectWorkspaces.workStatus.update"; input: OpenCodexWorkspaceWorkStatusInput }
  | { type: "projectWorkspaces.lock.read"; projectId: string; workspaceId: string; sourceId: string }
  | { type: "projectWorkspaces.lock.update"; input: OpenCodexWorkspaceLockInput }
  | { type: "projectWorkspaces.move"; input: OpenCodexWorkspaceMoveInput }
  | { type: "projectWorkspaces.moves.list"; projectId: string }
  | { type: "projectWorkspaces.moves.reconcile"; moveId: string }
  | { type: "projectWorkspaces.list"; projectId: string }
  | { type: "projectWorkspaces.activity"; projectId: string }
  | { type: "projectWorkspaces.changes.read"; input: OpenCodexFileContext }
  | { type: "projectWorkspaces.diskUsage.read"; input: OpenCodexFileContext }
  | { type: "projectWorkspaces.relocate"; projectId: string; workspaceId: string; sourceId: string;
      destinationPath: string; confirmIdentity: boolean }
  | { type: "projectWorkspaces.remove"; projectId: string; workspaceId: string; sourceId: string;
      deferred?: boolean; force?: boolean; expectedPath?: string }
  | { type: "projectWorkspaces.removals.inspect"; projectId: string; workspaceId: string; sourceId: string }
  | { type: "projectWorkspaces.removals.list"; projectId: string }
  | { type: "projectWorkspaces.removals.cancel" | "projectWorkspaces.removals.retry";
      removalId: string; projectId: string; sourceId: string; force?: boolean }
  | { type: "projectWorkspaces.removals.reconcile"; removalId: string }
  | { type: "projectWorkspaces.create"; input: OpenCodexWorkspaceCreateInput }
  | { type: "projectWorkspaces.creations.list"; projectId: string }
  | { type: "projectWorkspaces.creations.reconcile"; creationId: string }
  | { type: "projectWorkspaces.execution.reconcile"; workspaceId: string }
  | { type: "threads.workspace.select"; threadId: string; workspaceId: string }
  | { type: "threads.workspace.reconcile"; threadId: string }
  | { type: "threads.workspace.history"; threadId: string }
  | { type: "projects.open"; projectPath: string; sourceId?: string | null; createIfMissing?: boolean }
  | { type: "projects.clone"; repositoryUrl: string; destinationPath: string; sourceId: string }
  | { type: "projects.statistics.read"; projectPath: string; sourceId: string | null }
  | { type: "projects.pickDirectory"; mode: "open" | "create"; sourceId?: string | null }
  | { type: "projects.setHidden"; projectId: string; isHidden: boolean }
  | { type: "projects.displayName.update"; projectId: string; displayName: string | null }
  | { type: "projects.preferences.update"; projectId: string; patch: Partial<OpenCodexProjectPreferences> }
  | { type: "projects.context.sync"; workspaceId?: string; projectId: string }
  | { type: "projects.context.pickFolder" }
  | { type: "projects.delete"; projectId: string }
  | { type: "projectGroups.list" }
  | {
      type: "projectGroups.create";
      name: string;
      color?: OpenCodexSourceColor;
      parentGroupId?: string | null;
    }
  | {
      type: "projectGroups.update";
      groupId: string;
      patch: { name?: string; color?: OpenCodexSourceColor; isCollapsed?: boolean };
    }
  | { type: "projectGroups.delete"; groupId: string }
  | { type: "projectGroups.assignProject"; projectId: string; groupId: string | null }
  | { type: "attachments.pickFiles" }
  | { type: "attachments.pickImages" }
  | { type: "sources.list" }
  | { type: "sources.resources.read"; sourceId: string }
  | {
      type: "sources.create";
      name: string;
      kind: OpenCodexSourceKind;
      settings: OpenCodexSourceSettingsPatch;
    }
  | { type: "sources.sync"; sourceId?: string | null }
  | { type: "sources.codexRelease.check"; force?: boolean }
  | { type: "sources.codexUpdate.apply"; sourceId: string }
  | { type: "sources.delete"; sourceId: string }
  | {
      type: "sources.update";
      sourceId: string;
      patch: {
        name?: string;
        settings?: OpenCodexSourceSettingsPatch;
      };
    }
  | { type: "sources.pickExecutable" }
  | {
      type: "files.search"; workspaceId?: string;
      projectPath: string;
      sourceId: string | null;
      query: string;
      limit?: number;
      searchMode?: OpenCodexFileSearchMode;
    }
  | {
      type: "skills.search"; workspaceId?: string;
      projectPath: string;
      sourceId: string | null;
      query: string;
      limit?: number;
    }
  | {
      type: "threads.list";
      scope: OpenCodexThreadScope;
      projectPath?: string | null;
      sourceId?: string | null;
      searchTerm?: string;
      archived?: boolean;
    }
  | { type: "discussions.list"; archived?: boolean }
  | { type: "discussions.create"; sourceId: string; clientDraftId: string }
  | { type: "discussions.cancelCreation"; environmentId: string; sourceId: string | null }
  | { type: "threads.open"; threadId: string; sourceId?: string | null }
  | { type: "threads.goal.read"; threadId: string; sourceId?: string | null }
  | {
      type: "threads.goal.set";
      threadId: string;
      sourceId?: string | null;
      objective?: OpenCodexThreadGoalPatch["objective"];
      status?: OpenCodexThreadGoalStatus | null;
      tokenBudget?: OpenCodexThreadGoalPatch["tokenBudget"];
    }
  | { type: "threads.goal.clear"; threadId: string; sourceId?: string | null }
  | {
      type: "threads.eventLog.read";
      threadId: string;
      sourceId?: string | null;
      limit?: number;
    }
  | {
      type: "threads.turnDiagnostic.read";
      threadId: string;
      sourceId?: string | null;
      turnId: string;
    }
  | { type: "threads.subAgents.list"; sourceId: string | null; parentThreadId: string }
  | ({ type: "threads.collaboration.list" } & OpenCodexCollaborationQuery)
  | { type: "threads.readReadonly"; sourceId: string | null; threadId: string }
  | DaemonThreadReadPageRequest
  | DaemonThreadReadActiveTurnRequest
  | DaemonThreadResumeLiveRequest
  | { type: "threads.loadOlder"; threadId: string }
  | { type: "threads.recover"; threadId: string }
  | { type: "threads.runtimeStatus.read"; threadId: string }
  | { type: "threads.create"; clientDraftId?: string; workspaceId?: string; projectPath?: string | null; sourceId?: string | null }
  | { type: "threads.rename"; threadId: string; name: string }
  | { type: "threads.archive"; threadId: string }
  | { type: "threads.delete"; threadId: string }
  | { type: "threads.unarchive"; threadId: string }
  | {
      type: "threads.updateComposerSettings";
      threadId: string;
      model: string | null;
      reasoningEffort: OpenCodexReasoningEffort | null;
      serviceTier?: OpenCodexServiceTier | null;
    }
  | { type: "thread.review"; threadId: string; projectPath?: string | null }
  | { type: "thread.compact"; threadId: string; projectPath?: string | null }
  | { type: "system.openLink"; workspaceId?: string; href: string; projectPath?: string | null; sourceId?: string | null }
  | { type: "system.openLinkFolder"; href: string; projectPath: string | null; sourceId: string | null }
  | { type: "system.openProject"; workspaceId?: string; projectPath: string; sourceId: string | null }
  | { type: "system.openProjectFolder"; workspaceId?: string; projectPath: string; sourceId: string | null }
  | { type: "system.openProjectTerminal"; workspaceId?: string; projectPath: string; sourceId: string | null }
  | {
      type: "turn.start";
      /** Reuse the same UUID and payload to recover an earlier Rust send. */
      clientRequestId?: string;
      workspaceId?: string | null;
      threadId: string | null;
      projectPath?: string | null;
      sourceId?: string | null;
      text: string;
      attachments?: OpenCodexAttachment[];
      references?: OpenCodexComposerReference[];
      model?: string | null;
      reasoningEffort?: OpenCodexReasoningEffort | null;
      serviceTier?: OpenCodexServiceTier | null;
    }
  | {
      type: "turn.steer";
      /** Reuse the same UUID and payload to recover an earlier Rust send. */
      clientRequestId?: string;
      sourceId?: string | null;
      threadId: string;
      turnId: string;
      text: string;
      attachments?: OpenCodexAttachment[];
      references?: OpenCodexComposerReference[];
    }
  | {
      type: "turn.editLast";
      threadId: string;
      expectedTurnId?: string;
      projectPath?: string | null;
      sourceId?: string | null;
      text: string;
      attachments?: OpenCodexAttachment[];
      references?: OpenCodexComposerReference[];
      model?: string | null;
      reasoningEffort?: OpenCodexReasoningEffort | null;
      serviceTier?: OpenCodexServiceTier | null;
    }
  | { type: "turn.interrupt"; threadId: string; turnId: string }
  | { type: "approval.respond"; approvalId: string; decision: OpenCodexApprovalDecision }
  | { type: "project.trust"; projectPath: string; sourceId?: string }
  | { type: "project.trust.dismiss"; projectPath: string; sourceId?: string }
  | { type: "models.list" }
  | { type: "usage.read"; sourceId?: string | null }
  | {
      type: "usage.history.read";
      sourceId: string;
      from: string;
      to: string;
      aggregation?: OpenCodexUsageHistoryAggregation;
    }
  | {
      type: "usage.reset.consume";
      sourceId: string;
      creditId: string;
      idempotencyKey: string;
    }
  | { type: "discord.reconnect" }
  | { type: "plugins.list"; sourceId: string | null }
  | { type: "plugins.installed"; sourceId: string | null }
  | {
      type: "plugins.search";
      sourceId: string | null;
      searchTerm: string;
      cursor?: string | null;
      limit?: number;
    }
  | { type: "plugins.refresh"; sourceId: string | null }
  | {
      type: "plugins.read";
      sourceId: string | null;
      marketplaceName: string;
      marketplacePath: string | null;
      pluginName: string;
    }
  | {
      type: "plugins.install";
      sourceId: string | null;
      marketplaceName: string;
      marketplacePath: string | null;
      pluginName: string;
    }
  | { type: "plugins.uninstall"; sourceId: string | null; pluginId: string }
  | { type: "docker.host.snapshot.read" }
  | { type: "docker.host.container.start"; containerId: string }
  | { type: "docker.host.container.stop"; containerId: string }
  | { type: "docker.host.container.restart"; containerId: string }
  | { type: "docker.host.container.logs.read"; containerId: string; tail?: number }
  | { type: "docker.compose.snapshot.read"; composeFile?: string; workspaceId?: string; projectPath: string; sourceId: string }
  | {
      type: "docker.compose.service.up"; composeFile?: string; workspaceId?: string;
      projectPath: string;
      sourceId: string;
      serviceName: string;
    }
  | {
      type: "docker.compose.service.stop"; composeFile?: string; workspaceId?: string;
      projectPath: string;
      sourceId: string;
      serviceName: string;
    }
  | {
      type: "docker.compose.service.restart"; composeFile?: string; workspaceId?: string;
      projectPath: string;
      sourceId: string;
      serviceName: string;
    }
  | {
      type: "docker.compose.service.logs.read"; composeFile?: string; workspaceId?: string;
      projectPath: string;
      sourceId: string;
      serviceName: string;
      tail?: number;
    }
  | { type: "git.version" }
  | { type: "git.status"; workspaceId?: string; projectPath: string; sourceId: string | null }
  | {
      type: "git.fileDiff.read";
      workspaceId: string;
      projectId: string;
      projectPath: string;
      sourceId: string | null;
      path: string;
      comparison: OpenCodexGitDiffComparison;
    }
  | { type: "git.init"; workspaceId?: string; projectPath: string; sourceId: string | null }
  | { type: "git.remotes"; workspaceId?: string; projectPath: string; sourceId: string | null }
  | { type: "git.remote.upsert"; workspaceId?: string; projectPath: string; sourceId: string | null; name: string; url: string; mode?: "add" | "update" }
  | { type: "git.remote.remove"; workspaceId?: string; projectPath: string; sourceId: string | null; name: string }
  | { type: "git.branches"; workspaceId?: string; projectPath: string; sourceId: string | null }
  | { type: "git.tags"; workspaceId?: string; projectPath: string; sourceId: string | null }
  | { type: "git.tags.fetch"; workspaceId?: string; projectPath: string; sourceId: string | null }
  | {
      type: "git.tags.push"; workspaceId?: string;
      projectPath: string;
      sourceId: string | null;
    }
  | {
      type: "git.tag.create"; workspaceId?: string;
      projectPath: string;
      sourceId: string | null;
      tagName: string;
    }
  | {
      type: "git.tag.push"; workspaceId?: string;
      projectPath: string;
      sourceId: string | null;
      tagName: string;
      force: boolean;
    }
  | { type: "git.tag.commitsSince"; workspaceId?: string; projectPath: string; sourceId: string | null; tagName: string }
  | { type: "git.log"; workspaceId?: string; projectPath: string; sourceId: string | null; limit: number; skip: number }
  | { type: "git.commit.details"; workspaceId?: string; projectPath: string; sourceId: string | null; hash: string }
  | {
      type: "git.checkout"; workspaceId?: string;
      projectPath: string;
      sourceId: string | null;
      branchName: string;
      branchKind: OpenCodexGitBranchKind;
    }
  | { type: "git.branch.create"; workspaceId?: string; projectPath: string; sourceId: string | null; branchName: string }
  | { type: "git.merge"; workspaceId?: string; projectPath: string; sourceId: string | null; branchName: string }
  | {
      type: "git.merge.to"; workspaceId?: string;
      projectPath: string;
      sourceId: string | null;
      targetBranchName: string;
      allowDirtyWorktree?: boolean;
    }
  | { type: "git.stage"; workspaceId?: string; projectPath: string; sourceId: string | null; paths: string[] }
  | { type: "git.unstage"; workspaceId?: string; projectPath: string; sourceId: string | null; paths: string[] }
  | {
      type: "git.commit"; workspaceId?: string;
      projectPath: string;
      sourceId: string | null;
      projectId: string;
      message: string;
    }
  | { type: "git.pull"; workspaceId?: string; projectPath: string; sourceId: string | null }
  | { type: "git.fetch"; workspaceId?: string; projectPath: string; sourceId: string | null }
  | { type: "git.push"; workspaceId?: string; projectPath: string; sourceId: string | null }
  | { type: "git.branch.publish"; workspaceId?: string; projectPath: string; sourceId: string | null }
  | { type: "projectCommands.list"; projectId: string }
  | { type: "projectCommands.groups.list"; projectId: string }
  | { type: "projectCommands.groups.create"; projectId: string; name: string }
  | { type: "projectCommands.groups.rename"; projectId: string; name: string; newName: string }
  | { type: "projectCommands.groups.delete"; projectId: string; name: string }
  | { type: "projectCommands.groups.assign"; projectId: string; commandId: string; name: string | null }
  | { type: "projectWorkspaces.prepare"; input: OpenCodexWorkspacePreparationInput }
  | {
      type: "projectCommands.create";
      projectId: string;
      name: string;
      command: string;
      executionMode: OpenCodexCommandExecutionMode;
      persistLogs: boolean;
      groupName?: string | null;
      isFavorite?: boolean;
    }
  | {
      type: "projectCommands.update";
      commandId: string;
      patch: {
        name?: string;
        command?: string;
        executionMode?: OpenCodexCommandExecutionMode;
        persistLogs?: boolean;
        groupName?: string | null;
        isFavorite?: boolean;
      };
    }
  | { type: "projectCommands.delete"; commandId: string }
  | { type: "projectCommands.reorder"; projectId: string; commandIds: string[] }
  | {
      type: "projectCommands.run"; workspaceId?: string;
      commandId: string;
      projectPath: string;
      sourceId: string | null;
    }
  | { type: "projectCommands.stop"; runId: string }
  | { type: "projectRules.list"; workspaceId?: string; projectId: string }
  | {
      type: "projectRules.create";
      projectId: string;
      name: string;
      pattern: string[];
      decision: OpenCodexCommandRuleDecision;
      justification: string | null;
      matchExamples: string[];
      notMatchExamples: string[];
      enabled: boolean;
    }
  | {
      type: "projectRules.update";
      ruleId: string;
      patch: {
        name?: string;
        pattern?: string[];
        decision?: OpenCodexCommandRuleDecision;
        justification?: string | null;
        matchExamples?: string[];
        notMatchExamples?: string[];
        enabled?: boolean;
      };
    }
  | { type: "projectRules.delete"; ruleId: string }
  | { type: "projectRules.apply"; workspaceId?: string; projectId: string; force?: boolean }
  | { type: "projectRules.test"; workspaceId?: string; projectId: string; command: string }
  | { type: "projectRules.restart"; workspaceId?: string; projectId: string }
  | { type: "projectTasks.list"; projectId: string }
  | {
      type: "projectTasks.create";
      projectId: string;
      title: string;
      description: string;
      status: "todo" | "inProgress" | "toValidate" | "done";
    }
  | {
      type: "projectTasks.update";
      taskId: string;
      patch: {
        title?: string;
        description?: string;
        status?: "todo" | "inProgress" | "toValidate" | "done";
      };
    }
  | { type: "projectTasks.delete"; taskId: string }
  | { type: "projectGoals.list"; projectId: string; includeArchived?: boolean }
  | {
      type: "projectGoals.create";
      projectId: string;
      name: string;
      objective: string;
      tokenBudget: number | null;
    }
  | { type: "projectGoals.update"; goalId: string; patch: OpenCodexProjectGoalPatch }
  | {
      type: "projectGoals.execution.update";
      goalId: string;
      patch: OpenCodexProjectGoalExecutionPatch;
    }
  | { type: "projectGoals.archive"; goalId: string }
  | { type: "projectGoals.unarchive"; goalId: string }
  | { type: "projectGoals.delete"; goalId: string }
  | { type: "commitPrompt.get" }
  | { type: "commitPrompt.update"; prompt: string }
  | { type: "commitPrompt.reset" }
  | {
      type: "git.commitMessage.generate"; workspaceId?: string;
      projectPath: string;
      sourceId: string | null;
      instruction: string;
      model: string | null;
      reasoningEffort: OpenCodexReasoningEffort | null;
      language: OpenCodexCommitMessageLanguage;
    }
  | {
      type: "logs.list";
      beforeCreatedAt?: string | null;
      beforeId?: string | null;
      limit?: number;
      types?: OpenCodexLogType[];
    }
  | { type: "logs.delete"; logId: string }
  | {
      type: "logs.clear";
      mode: "all" | "olderThan";
      amount?: number;
      unit?: OpenCodexLogRetentionUnit;
    }
  | {
      type: "logs.create";
      logType: OpenCodexLogType;
      message: string;
      details?: unknown;
      category?: OpenCodexLogCategory;
    }
  | { type: "settings.get" }
  | { type: "settings.update"; patch: Partial<OpenCodexSettings> }
  | { type: "emojiCatalog.get" }
  | { type: "emojiCatalog.update"; overrides: OpenCodexEmojiCatalogOverrides };
