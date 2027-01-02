// @vitest-environment jsdom
import { runInAction } from "mobx";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type {
  OpenCodexRequest, OpenCodexSource, RemoteAccessState, RemoteProjectSharingMode
} from "@open-codex-ui/opencodex-protocol";
import { HomeProjectsViewX } from "../src/components/home/HomeProjectsView";
import { ProjectThreadListX } from "../src/components/projects/ProjectThreadList";
import { RootStore } from "../src/stores/RootStore";
import { ProjectStore } from "../src/stores/project/ProjectStore";
import { createProject, createStatus } from "./ProjectGitReferencesStore.fixture";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({ i18n: { language: "fr" }, t: (key: string) => key })
}));

let container: HTMLDivElement;
let renderer: Root;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.body.appendChild(document.createElement("div"));
  renderer = createRoot(container);
});

afterEach(async () => {
  await act(async () => renderer.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

describe("Project sharing options", () => {
  it("should share the exact project chosen from the Home menu in selective mode", async () => {
    const { project, store, request } = fixture("selected");
    await act(async () => renderer.render(<HomeProjectsViewX store={store} />));
    const control = await openSharingControl("home.projectActions", "remoteAccess.shareProject");

    expect(control.checked).toBe(false);
    await act(async () => control.click());

    expect(request).toHaveBeenCalledWith({
      type: "remoteAccess.shareProject", projectId: project.id, sourceId: project.sourceId, enabled: true
    });
    expect(control.checked).toBe(true);
  });

  it("should exclude and restore the open project from its sidebar menu in global mode", async () => {
    const { project, store, request } = fixture("allExceptExcluded");
    const projectStore = new ProjectStore(project, store);
    try {
      await act(async () => renderer.render(
        <ProjectThreadListX store={store} projectStore={projectStore} onOpenSubAgentDialog={vi.fn()} />
      ));
      const control = await openSharingControl("sidebar.projectActions", "remoteAccess.excludeProject");

      expect(control.checked).toBe(false);
      await act(async () => control.click());
      expect(request).toHaveBeenCalledWith({
        type: "remoteAccess.shareProject", projectId: project.id, sourceId: project.sourceId, enabled: false
      });
      expect(control.checked).toBe(true);

      await act(async () => control.click());
      expect(request).toHaveBeenCalledWith({
        type: "remoteAccess.shareProject", projectId: project.id, sourceId: project.sourceId, enabled: true
      });
      expect(control.checked).toBe(false);
    } finally {
      await act(async () => renderer.render(null));
      projectStore.clearMemory();
    }
  });
});

/** Mounts the real project stores with deterministic responses from the local daemon. */
function fixture(sharingMode: RemoteProjectSharingMode) {
  const project = createProject();
  let state: RemoteAccessState = {
    connection: "online",
    paired: { relayUrl: "http://127.0.0.1:8765/", account: "owner", label: "Studio", autoConnect: true },
    pending: null,
    sharingMode,
    shareCommandDetails: false,
    sharedProjectIds: sharingMode === "selected" ? [] : [project.id]
  };
  const request = vi.fn(async (input: OpenCodexRequest): Promise<unknown> => {
    if (input.type === "projectGroups.list") return { groups: [], items: [] };
    if (input.type === "git.status") return createStatus();
    if (input.type === "remoteAccess.read") return state;
    if (input.type === "remoteAccess.shareProject") {
      state = { ...state, sharedProjectIds: input.enabled ? [input.projectId] : [] };
      return state;
    }
    throw new Error(`Unexpected request ${input.type}`);
  });
  const store = new RootStore({ request, onEvent: () => () => undefined });
  runInAction(() => {
    store.appStore.remotePairingAvailable = true;
    store.projectsStore.projects = [project];
    store.sourcesStore.sources = [{
      id: project.sourceId, name: "Local", kind: "local", settings: { color: "blue" }, codex: { status: "ready" }
    } as OpenCodexSource];
  });
  return { project, store, request };
}

/** Opens the project actions and finds the switch by its label in the actual dialog. */
async function openSharingControl(menuLabel: string, switchLabel: string): Promise<HTMLInputElement> {
  const menuButton = container.querySelector<HTMLButtonElement>(`button[aria-label="${menuLabel}"]`)!;
  vi.spyOn(menuButton, "getBoundingClientRect").mockReturnValue(new DOMRect(10, 10, 24, 24));
  await act(async () => menuButton.click());
  const item = [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')]
    .find(element => element.textContent?.trim() === "project.options");
  expect(item).toBeDefined();
  await act(async () => item!.click());
  const dialog = document.querySelector<HTMLElement>('[role="dialog"]')!;
  const label = [...dialog.querySelectorAll("label")].find(element => element.textContent === switchLabel);
  expect(label).toBeDefined();
  return label!.querySelector<HTMLInputElement>('input[role="switch"]')!;
}
