// @vitest-environment jsdom
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { describe, expect, it, vi } from "vitest";
import { ProjectViewX } from "../src/components/projects/ProjectView";
import { ProjectFilesStore } from "../src/stores/files/ProjectFilesStore";
import type { ProjectStore } from "../src/stores/project/ProjectStore";
import type { RootStore } from "../src/stores/RootStore";

vi.mock("react-i18next", () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock("../src/components/chat/ChatView", () => ({
  ChatViewX: () => <textarea defaultValue="Draft message" />
}));
vi.mock("../src/components/discussions/DiscussionsSidebar", () => ({ DiscussionsSidebarX: () => null }));
vi.mock("../src/components/projects/ProjectThreadList", () => ({ ProjectThreadListX: () => null }));
vi.mock("../src/components/projects/ProjectSidePanel", () => ({ ProjectSidePanelX: () => null }));
vi.mock("../src/components/threads/SubAgentThreadsDialog", () => ({ SubAgentThreadsDialogX: () => null }));
vi.mock("../src/components/files/FileDocumentView", () => ({
  FileDocumentViewX: () => <pre className="files-editor" style={{ visibility: "visible" }}>Diff</pre>
}));

const stylesheetPath = resolve(dirname(fileURLToPath(import.meta.url)), "../src/styles/files.css");

describe("Project file tabs", () => {
  it("should hide the entire diff pane when the chat tab is selected", async () => {
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
    const container = document.body.appendChild(document.createElement("div"));
    const stylesheet = document.head.appendChild(document.createElement("style"));
    stylesheet.textContent = readFileSync(stylesheetPath, "utf8");
    const renderer = createRoot(container);

    try {
      const store = { request: vi.fn().mockResolvedValue({ ok: true, value: {
        content: "services: {}", revision: "1", bom: false, eol: "lf", readOnly: false
      } }) } as unknown as RootStore;
      const files = new ProjectFilesStore({} as ProjectStore, store);
      await files.open({
        sourceId: "local", projectId: "project", workspaceId: "main",
        workspacePath: "/project", path: "docker-compose.yml"
      }, "Main", undefined, { origin: "git", gitDiff: { comparison: "workingTree", fileState: "modified" } });
      const file = files.active!;
      file.edit("services: { app: {} }");
      const projectStore = {
        project: { id: "project", kind: "project", sourceId: "local" },
        layoutStore: { isSidePanelCollapsed: false },
        workspacePath: "/project",
        selectedChat: null,
        files
      } as unknown as ProjectStore;
      await act(async () => renderer.render(<ProjectViewX store={store} projectStore={projectStore} />));

      const editorPane = container.querySelector<HTMLDivElement>(".files-central-editor")!;
      const composer = container.querySelector("textarea");
      const chatTab = container.querySelector<HTMLButtonElement>('[role="tab"][aria-label="files.chat"]')!;
      const fileTab = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="tab"]'))
        .find(tab => tab.textContent?.includes(file.name))!;
      expect(getComputedStyle(editorPane).display).toBe("flex");

      await act(async () => chatTab.click());

      expect(chatTab.getAttribute("aria-selected")).toBe("true");
      expect(getComputedStyle(editorPane).display).toBe("none");
      expect(container.querySelector("textarea")).toBe(composer);
      expect(composer?.value).toBe("Draft message");

      await act(async () => fileTab.click());

      expect(getComputedStyle(editorPane).display).toBe("flex");
      expect(files.active).toBe(file);
      expect(file.viewMode).toBe("diff");
      expect(file.isDirty).toBe(true);
    } finally {
      await act(async () => renderer.unmount());
      container.remove();
      stylesheet.remove();
      vi.unstubAllGlobals();
    }
  });
});
