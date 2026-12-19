import { makeAutoObservable } from "mobx";

import type { OpenCodexEvent } from "@open-codex-ui/opencodex-protocol";

import type { ProjectStore } from "./ProjectStore";
import type { ProjectsStore } from "./ProjectsStore";
import type { RootStore } from "../RootStore";
import type { RootChildStore } from "../RootChildStore";

/** Project trust request held until the user accepts or dismisses it. */
export type ProjectTrustRequest = {
  projectPath: string;
  disabledFolders: string[];
  sourceId?: string;
};

/**
 * Stores project trust requests until they can be shown or attached to a project.
 */
export class ProjectTrustStore implements RootChildStore {
  /** Source-scoped requests awaiting a matching project store. */
  private readonly pending = new Map<string, ProjectTrustRequest>();

  /**
   * Creates the project trust store.
   *
   * @param projectsStore Store used to find opened projects.
   * @param root Root store used for backend requests.
   */
  constructor(
    private readonly projectsStore: ProjectsStore,
    private readonly root: RootStore
  ) {
    makeAutoObservable<ProjectTrustStore, "projectsStore" | "root">(this, {
      projectsStore: false,
      root: false
    });
  }

  /**
   * Returns the trust request currently shown by the trust dialog.
   *
   * @returns Active trust request, or `null` when none is pending.
   */
  get currentTrustRequest(): ProjectTrustRequest | null {
    const activeProjectRequest = this.root.activeProjectStore?.trustRequest ?? null;

    if (activeProjectRequest !== null) {
      return activeProjectRequest;
    }

    const anyProjectRequest = this.findAnyProjectTrustRequest();

    if (anyProjectRequest !== null) {
      return anyProjectRequest;
    }

    return this.pending.values().next().value ?? null;
  }

  /** Names the owner of the displayed trust request when its source is loaded. */
  get currentSourceName(): string | null {
    const sourceId = this.currentTrustRequest?.sourceId;
    return this.root.sourcesStore.sources.find((source) => source.id === sourceId)?.name ?? null;
  }

  /**
   * Applies project trust lifecycle events from the backend.
   *
   * @param event Event payload to process.
   *
   * @returns Nothing.
   */
  handleEvent(event: OpenCodexEvent): void {
    switch (event.type) {
      case "project.trust.required":
        this.addTrustRequest({
          projectPath: event.projectPath,
          disabledFolders: event.disabledFolders,
          ...(event.sourceId === undefined ? {} : { sourceId: event.sourceId })
        });
        return;
      case "project.trust.completed":
        this.clearTrustRequest(event.projectPath, event.sourceId);
        return;
      default:
        return;
    }
  }

  /**
   * Confirms a project trust request through the backend.
   *
   * @param projectPath Project path to trust.
   *
   * @returns Nothing.
   */
  trustProject(projectPath: string, sourceId?: string): void {
    void this.root.request({
      type: "project.trust", projectPath,
      ...(sourceId === undefined ? {} : { sourceId })
    });
  }

  /**
   * Dismisses a project trust request locally and in the backend.
   *
   * @param projectPath Project path to dismiss.
   *
   * @returns Nothing.
   */
  dismissProjectTrustRequest(projectPath: string, sourceId?: string): void {
    this.clearTrustRequest(projectPath, sourceId);
    void this.root.request({
      type: "project.trust.dismiss", projectPath,
      ...(sourceId === undefined ? {} : { sourceId })
    });
  }

  /**
   * Moves a pending trust request to a project once it is available.
   *
   * @param projectStore Project store that may own the pending request.
   *
   * @returns Nothing.
   */
  attachPendingTrustRequest(projectStore: ProjectStore): void {
    for (const [key, request] of this.pending) {
      if (request.projectPath === projectStore.projectPath
        && (request.sourceId === undefined || request.sourceId === projectStore.project.sourceId)) {
        projectStore.setTrustRequest(request);
        this.pending.delete(key);
        return;
      }
    }
  }

  /**
   * Routes a trust request to its project or keeps it pending.
   *
   * @param request Trust request.
   */
  private addTrustRequest(request: ProjectTrustRequest): void {
    const projectStore = this.findSingleProjectStoreByPath(request.projectPath, request.sourceId);

    if (projectStore !== null) {
      projectStore.setTrustRequest(request);
      return;
    }

    this.pending.set(JSON.stringify([request.sourceId, request.projectPath]), request);
  }

  /**
   * Clears trust requests for one project path.
   *
   * @param projectPath Project path.
   */
  private clearTrustRequest(projectPath: string, sourceId?: string): void {
    for (const [key, request] of this.pending) {
      if (request.projectPath === projectPath && (sourceId === undefined || request.sourceId === sourceId)) {
        this.pending.delete(key);
      }
    }

    for (const projectStore of this.projectsStore.projectStoresById.values()) {
      projectStore.clearTrustRequest(projectPath, sourceId);
    }
  }

  /**
   * Finds a unique opened project store by path.
   *
   * @param projectPath Project path.
   * @returns Matching project store, or `null`.
   */
  private findSingleProjectStoreByPath(projectPath: string, sourceId?: string): ProjectStore | null {
    const matches = Array.from(this.projectsStore.projectStoresById.values())
      .filter((projectStore) => projectStore.projectPath === projectPath
        && (sourceId === undefined || projectStore.project.sourceId === sourceId));

    return matches.length === 1 ? matches[0] ?? null : null;
  }

  /**
   * Finds any trust request already attached to a project store.
   *
   * @returns Trust request, or `null`.
   */
  private findAnyProjectTrustRequest(): ProjectTrustRequest | null {
    for (const projectStore of this.projectsStore.projectStoresById.values()) {
      if (projectStore.trustRequest !== null) {
        return projectStore.trustRequest;
      }
    }

    return null;
  }
}
