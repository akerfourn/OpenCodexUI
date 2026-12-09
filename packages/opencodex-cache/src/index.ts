/**
 * Re-exports the cache repository contracts and SQLite implementation.
 */
export type {
  CachedProjectGoal,
  CachedProjectGoalCreateInput,
  CachedProjectGoalStatus,
  CachedProjectGoalUpdateInput,
  CachedCollaborationEvent,
  CachedCollaborationEventQuery,
  CachedProject,
  CachedProjectPreferences,
  CachedProjectGroup,
  CachedProjectGroupsSnapshot,
  CachedProjectTreeItem,
  CachedProjectGroupCreateInput,
  CachedProjectGroupUpdateInput,
  CachedProjectCommand,
  CachedProjectCommandCreateInput,
  CachedCommandRuleDecision,
  CachedProjectCommandRule,
  CachedProjectCommandRuleCreateInput,
  CachedProjectCommandRuleFileState,
  CachedProjectCommandRuleUpdateInput,
  CachedProjectCommandReorderInput,
  CachedProjectCommandUpdateInput,
  CachedProjectTask,
  CachedProjectTaskCreateInput,
  CachedProjectTaskStatus,
  CachedProjectTaskUpdateInput,
  CachedProjectTokenUsageStatistics,
  CachedLogCreateInput,
  CachedLogCategory,
  CachedLogClearFilter,
  CachedLogEntry,
  CachedLogListQuery,
  CachedLogPage,
  CachedLogType,
  CachedModelCatalog,
  CachedSource,
  CachedSourceBase,
  CachedSourceCodexDetection,
  CachedSourceCommandMode,
  CachedSourceCustomSettings,
  CachedSourceKind,
  CachedSourceLocalSettings,
  CachedSourceSettings,
  CachedSourceSettingsPatch,
  CachedSourceSshSettings,
  CachedSourceWslSettings,
  CachedThreadDelta,
  CachedThreadScope,
  CachedThreadSnapshot,
  CachedThreadSummary,
  CachedThreadSyncState,
  CachedThreadTokenUsage,
  CachedThreadTokenUsageBreakdown,
  CachedThreadTokenUsageSnapshot,
  CachedThreadTokenUsageSnapshotQuery,
  CachedSourceTokenUsageSnapshotQuery,
  CachedTurnExecutionSettings,
  CachedTurnExecutionMetadata,
  CachedUsageRateLimitSnapshot,
  CachedUsageRateLimitSnapshotOrigin,
  CachedUsageRateLimitSnapshotQuery,
  OpenCodexCacheRepository,
  ThreadListCacheQuery
} from "./types.js";
export {
  createOpenCodexSqliteCacheRepository,
  SqliteOpenCodexCacheRepository,
  type SqliteOpenCodexCacheRepositoryOptions
} from "./SqliteOpenCodexCacheRepository.js";
export { createProjectIdentity, normalizeProjectPath, type ProjectIdentity } from "./projectIdentity.js";
export { mapSourceRow as decodeSourceRecord } from "./sqlite/shared/mappers.js";
export type { WorkspaceCacheRepository, WorkspaceExecutionReservation } from "./types/workspaces.js";
export type { DebugRepository } from "./types/debug.js";
export type { WorkspaceTransitionRecord, WorkspaceTransitionRepository } from "./types/workspaceTransitions.js";
export type { WorkspaceCreationInput, WorkspaceCreationRepository } from "./types/workspaceCreations.js";
export type { WorkspaceRemovalRepository } from "./types/workspaceRemovals.js";

export type { WorkspaceMoveInput, WorkspaceMoveRepository } from "./types/workspaceMoves.js";
