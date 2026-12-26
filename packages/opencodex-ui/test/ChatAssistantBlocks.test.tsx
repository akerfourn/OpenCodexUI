// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { MarkdownMessage } from "../src/components/messages/MarkdownMessage";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, values?: { branch?: string }) => values?.branch ?? key
  })
}));

const review = [
  String.raw`::code-comment{title="Keep the \"draft\"", body="Avoid clearing <b>local edits</b>.",`,
  String.raw`file="D:\workspace\[draft]\editor.ts", start=98, end=102, priority=2, confidence=0.95}`
].join(" ");
const stage = String.raw`::git-stage{cwd="D:\"}`;
let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  vi.unstubAllGlobals();
});

describe("assistant presentation blocks", () => {
  it("should render a review finding with a source-aware link to its line range", async () => {
    const onOpenLink = vi.fn();
    await act(async () => root.render(
      <MarkdownMessage markdown={`**Review**\n${review}\n*Done*`} renderAssistantBlocks
        onOpenLink={onOpenLink} requireModifiedClick />
    ));

    const finding = container.querySelector("aside");
    const link = finding?.querySelector("a");
    const href = String.raw`D:\workspace\[draft]\editor.ts#L98-L102`;
    expect(container.querySelector("strong")?.textContent).toBe("Review");
    expect(container.querySelector("em")?.textContent).toBe("Done");
    expect(finding?.textContent).toContain('[P2] Keep the "draft"');
    expect(finding?.textContent).toContain("Avoid clearing <b>local edits</b>.");
    expect(finding?.querySelector("b")).toBeNull();
    expect(link?.getAttribute("href")).toBe(href);
    expect(link?.textContent).toContain("editor.ts:98–102");

    await act(async () => link?.click());
    expect(onOpenLink).not.toHaveBeenCalled();
    await act(async () => link?.dispatchEvent(new MouseEvent("click", {
      bubbles: true, cancelable: true, ctrlKey: true
    })));
    expect(onOpenLink.mock.calls).toEqual([[href]]);
  });

  it("should display consecutive Git directives with their directory and branch", async () => {
    const output = [
      stage,
      '::git-commit{cwd="/workspace/my repo"}',
      '::git-push{cwd="/workspace/my repo" branch="fix/draft"}'
    ].join("\n");
    const onOpenLink = vi.fn();
    await act(async () => root.render(
      <MarkdownMessage markdown={output} renderAssistantBlocks onOpenLink={onOpenLink} />
    ));

    expect(container.textContent).toContain("message.gitDirective.git-stage");
    expect(container.textContent).toContain("message.gitDirective.git-commit");
    expect(container.textContent).toContain("message.gitDirective.git-push");
    expect(container.textContent).toContain("D:\\");
    expect(container.textContent).toContain("/workspace/my repo");
    expect(container.textContent).toContain("fix/draft");
    expect(container.querySelector("a, button")).toBeNull();
    expect(onOpenLink).not.toHaveBeenCalled();
  });

  it("should keep examples and invalid directives in Markdown without creating a link", async () => {
    const output = [
      `\`\`\`text\n${review}\n\`\`\``,
      `\`${stage}\``,
      `\\${stage}`,
      '::git-unrecognized{cwd="/workspace"}',
      '::git-push{cwd="/workspace"',
      '::code-comment{title="Open" body="Unsafe" file="javascript:alert(1)" start=1}',
      '::code-comment{title="Range" body="Invalid" file="src/editor.ts" start=10 end=2}'
    ].join("\n\n");
    await act(async () => root.render(
      <MarkdownMessage markdown={output} renderAssistantBlocks onOpenLink={vi.fn()} />
    ));

    expect(container.querySelector("aside, a")).toBeNull();
    expect(container.querySelector("pre")?.textContent).toContain("::code-comment");
    expect(container.querySelector("p code")?.textContent).toBe(stage);
    expect(container.textContent).toContain("::git-unrecognized");
    expect(container.textContent).toContain("javascript:alert(1)");
  });

  it("should keep a directive literal while it streams or when assistant blocks are disabled", async () => {
    const onOpenLink = vi.fn();
    await act(async () => root.render(<MarkdownMessage markdown={stage} onOpenLink={onOpenLink} />));
    expect(container.textContent).toContain("::git-stage");

    await act(async () => root.render(
      <MarkdownMessage markdown={stage} renderAssistantBlocks isStreaming onOpenLink={onOpenLink} />
    ));
    expect(container.textContent).toContain("::git-stage");

    await act(async () => root.render(
      <MarkdownMessage markdown={stage} renderAssistantBlocks onOpenLink={onOpenLink} />
    ));
    expect(container.textContent).toContain("message.gitDirective.git-stage");
  });
});
