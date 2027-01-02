/**
 * Holds Git state for one opened project.
 */
import { makeAutoObservable, runInAction } from "mobx";

import type {
  OpenCodexGitStatus,
  OpenCodexProject,
  OpenCodexProjectPreferences,
  OpenCodexRequest
} from "@open-codex-ui/opencodex-protocol";

import type { AppSettingsStore } from "../../app/AppSettingsStore";
import type { ProjectStore } from "../ProjectStore";
import type { RootStore } from "../../RootStore";
import { ProjectGitCommitStore } from "./ProjectGitCommitStore";
import { ProjectGitChangesStore } from "./ProjectGitChangesStore";
import { ProjectGitLogStore } from "./ProjectGitLogStore";
import type { ProjectGitLogContext } from "./ProjectGitLogStore";
import { ProjectGitReferencesStore } from "./ProjectGitReferencesStore";
import { ProjectGitSyncStore } from "./ProjectGitSyncStore";
import { ProjectGitStatusStore } from "./ProjectGitStatusStore";
import { ProjectGitTagStore } from "./ProjectGitTagStore";
import type { ProjectGitTagContext } from "./ProjectGitTagStore";
import {
  isCommitProtectedBranch,
  normalizeCommitProtectedBranches
} from "./gitCommitProtection";
import { cloneProjectPreferences } from "../projectPreferencesDto";
import { readErrorMessage } from "./gitErrorMessage";

/**
 * Stores Git status and actions for a project.
 */
export class ProjectGitStore {
  /** Current Git status and repository lifecycle state for the project. */
  readonly statusStore: ProjectGitStatusStore;
  /** Changed and staged file workflow state for the project. */
  readonly changesStore: ProjectGitChangesStore;
  /** Commit message editor and commit actions for the project. */
  readonly commitStore: ProjectGitCommitStore;
  /** Git branches, remotes, and remote synchronization actions for the project. */
  readonly referencesStore: ProjectGitReferencesStore;
  /** Explicit synchronization reviews and durable Git operation recovery. */
  readonly sync: ProjectGitSyncStore;
  /** Paginated Git history and commit details for this project. */
  readonly logStore: ProjectGitLogStore;
  /** Local and remote Git tag state for this project. */
  readonly tagStore: ProjectGitTagStore;
  /** Branches where OpenCodexUI must not create commits. */
  commitProtectedBranches: string[] = [];
  /** Whether protected-branch preferences are being persisted. */
  isUpdatingCommitProtectedBranches = false;
  /** Last generic Git error shown by the panel. */
  errorMessage: string | null = null;

  /**
   * Creates the Git store for one project.
   *
   * @param projectStore Owning project store.
   * @param root Root store used for backend requests.
   */
  constructor(
    private readonly projectStore: ProjectStore,
    private readonly root: RootStore,
    private readonly workspace?: { path: string; sourceId: string | null; workspaceId?: string }
  ) {
    this.statusStore = new ProjectGitStatusStore(this);
    this.changesStore = new ProjectGitChangesStore(this);
    this.commitStore = new ProjectGitCommitStore(this);
    this.referencesStore = new ProjectGitReferencesStore(this);
    this.sync = new ProjectGitSyncStore(this);
    const projectGitStore = this;
    const logContext: ProjectGitLogContext = {
      get isAvailable() {
        return projectGitStore.isAvailable;
      },
      get isRepository() {
        return projectGitStore.statusStore.isRepository;
      },
      get projectPath() {
        return workspace?.path ?? projectStore.projectPath;
      },
      get sourceId() {
        return workspace === undefined ? projectStore.project.sourceId : workspace.sourceId;
      },
      request<TResponse>(request: OpenCodexRequest): Promise<TResponse> {
        return projectGitStore.request<TResponse>(request);
      }
    };
    this.logStore = new ProjectGitLogStore(logContext);

    const tagContext: ProjectGitTagContext = {
      get isAvailable() {
        return projectGitStore.isAvailable;
      },
      get isRepository() {
        return projectGitStore.statusStore.isRepository;
      },
      get projectPath() {
        return workspace?.path ?? projectStore.projectPath;
      },
      get sourceId() {
        return workspace === undefined ? projectStore.project.sourceId : workspace.sourceId;
      },
      get projectId() {
        return projectStore.project.id;
      },
      get preferences() {
        return projectStore.project.preferences;
      },
      request<TResponse>(request: OpenCodexRequest): Promise<TResponse> {
        return projectGitStore.request<TResponse>(request);
      },
      reportWarning(message: string): void {
        projectGitStore.reportWarning(message);
      },
      setProject(project: OpenCodexProject): void {
        projectStore.setProject(project);
      }
    };
    this.tagStore = new ProjectGitTagStore(tagContext);

    makeAutoObservable<ProjectGitStore, "projectStore" | "root" | "statusStore" | "changesStore" | "commitStore" | "referencesStore" | "logStore" | "tagStore" | "sync">(
      this,
      {
        projectStore: false,
        root: false,
        statusStore: false,
        changesStore: false,
        commitStore: false,
        referencesStore: false,
        sync: false,
        logStore: false,
        tagStore: false
      },
      {
        autoBind: true
      }
    );
    this.applyProjectPreferences(projectStore.project.preferences);
  }

  /** Whether this project context supports Git and has a ready source. */
  get isAvailable(): boolean {
    return this.projectStore.project.kind !== "discussion" && this.projectStore.isCodexSourceReady;
  }

  /** A ready app-server can generate even if its separate CLI detection failed. */
  get canUseSourceForCommitGeneration(): boolean {
    if (this.projectStore.project.kind === "discussion") return false;
    const sourceId = this.sourceId;
    if (sourceId === null) return false;
    const sources = this.root.sourcesStore;
    const isDetectedReady = sourceId === this.projectStore.project.sourceId
      ? this.isAvailable
      : sources.isSourceReady(sourceId);
    if (isDetectedReady) return true;

    const source = sources.findSource(sourceId);
    return source?.codex.status === "unavailable" &&
      this.root.sourceInstancesStore.states.get(sourceId)?.phase === "ready";
  }

  /** Returns the project path used by Git requests. */
  get projectPath(): string {
    return this.workspace?.path ?? this.projectStore.projectPath;
  }

  /** Returns the source identifier used by Git requests. */
  get sourceId(): string | null {
    return this.workspace === undefined ? this.projectStore.project.sourceId : this.workspace.sourceId;
  }

  /** Returns the project identifier used by project metadata requests. */
  get projectId(): string {
    return this.projectStore.project.id;
  }

  /** Returns the current project preferences used as an update base. */
  get projectPreferences(): OpenCodexProjectPreferences {
    return this.projectStore.project.preferences;
  }

  /** Returns the branch currently reported by the latest Git status. */
  get currentBranchName(): string | null {
    return this.statusStore.status.branchName;
  }

  /** Whether the current branch is protected from OpenCodexUI commits. */
  get isCurrentBranchCommitProtected(): boolean {
    return isCommitProtectedBranch(this.currentBranchName, this.commitProtectedBranches);
  }

  /** Returns the application settings service used by Git workflows. */
  get settingsStore(): AppSettingsStore {
    return this.root.appStore.settingsStore;
  }

  /** Applies project metadata returned by a preference update. */
  setProject(project: OpenCodexProject): void {
    this.projectStore.setProject(project);
  }

  /** Sends one request through the owning backend transport. */
  request<TResponse>(request: OpenCodexRequest): Promise<TResponse> {
    const workspaceId = this.workspace?.workspaceId ?? this.projectStore.workspaces?.workspaces.find(
      (item) => item.path === this.projectPath && item.sourceId === this.sourceId)?.id;
    if (workspaceId !== undefined && request.type.startsWith("git.")) {
      return this.root.request<TResponse>({ ...request, workspaceId } as OpenCodexRequest);
    }
    return this.root.request<TResponse>(request);
  }

  /** Reports structured Git failures through the shared application journal and notification. */
  reportError(error: unknown): void {
    this.root.reportError(error, this.projectPath);
  }

  /**
   * Applies Git preferences to the child stores that consume them.
   *
   * @param preferences Project preferences.
   */
  applyProjectPreferences(preferences: OpenCodexProjectPreferences): void {
    this.changesStore.applyProjectPreferences(preferences);
    this.tagStore.applyProjectPreferences(preferences);
    this.commitProtectedBranches = normalizeCommitProtectedBranches(
      preferences.git?.commitProtectedBranches ?? []
    );
  }

  /**
   * Persists the branches protected from commits initiated by OpenCodexUI.
   *
   * @param branchNames Desired protected branch names.
   * @returns Whether the preference update succeeded.
   */
  async updateCommitProtectedBranches(branchNames: readonly string[]): Promise<boolean> {
    const nextBranchNames = normalizeCommitProtectedBranches(branchNames);

    if (
      this.isUpdatingCommitProtectedBranches ||
      nextBranchNames.join("\u0000") === this.commitProtectedBranches.join("\u0000")
    ) {
      return !this.isUpdatingCommitProtectedBranches;
    }

    const previousBranchNames = [...this.commitProtectedBranches];
    const currentPreferences = cloneProjectPreferences(this.projectPreferences);
    const preferences: OpenCodexProjectPreferences = {
      ...currentPreferences,
      git: {
        ...currentPreferences.git,
        commitProtectedBranches: nextBranchNames
      }
    };

    runInAction(() => {
      this.commitProtectedBranches = nextBranchNames;
      this.isUpdatingCommitProtectedBranches = true;
      this.errorMessage = null;
    });

    try {
      const project = await this.request<OpenCodexProject>({
        type: "projects.preferences.update",
        projectId: this.projectId,
        patch: preferences
      });

      runInAction(() => {
        this.setProject(project);
      });
      return true;
    } catch (error) {
      runInAction(() => {
        this.commitProtectedBranches = previousBranchNames;
        this.errorMessage = readErrorMessage(error);
      });
      return false;
    } finally {
      runInAction(() => {
        this.isUpdatingCommitProtectedBranches = false;
      });
    }
  }

  /**
   * Reconciles project-local Git state after a status snapshot is applied.
   *
   * @param status Git status snapshot.
   */
  reconcileStatus(status: OpenCodexGitStatus): void {
    this.commitStore.reconcileStatus(status);
    this.changesStore.reconcileStatus(status);
    this.root.projectsStore?.gitIndicators?.record(this.projectId, this.projectPath, this.sourceId, status);
  }

  /** Reports a non-fatal warning to the project UI and log. */
  private reportWarning(message: string): void {
    this.root.appStore.showWarningMessage(message);
    void this.root.request({
      type: "logs.create",
      logType: "warning",
      message,
      details: {
        projectPath: this.projectPath,
        sourceId: this.projectStore.project.sourceId
      }
    });
  }
}
