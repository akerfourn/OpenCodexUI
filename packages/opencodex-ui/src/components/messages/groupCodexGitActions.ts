import type { Element } from "hast";
import type { Root, RootContent } from "mdast";

/** Wraps adjacent Git notices for one directory, preserving Markdown boundaries. */
export function groupCodexGitActions(node: Root | RootContent): void {
  if (!("children" in node)) return;
  const children: RootContent[] = [];
  let group: { cwd: string; actions: Element[] } | null = null;

  for (const child of node.children) {
    const data = child.type === "paragraph" ? child.data : undefined;
    const properties = data?.hProperties;
    const cwd = properties?.["data-git-cwd"];
    if (data?.hName !== "codex-git-action" || properties === undefined || typeof cwd !== "string") {
      group = null;
      groupCodexGitActions(child);
      children.push(child);
      continue;
    }

    if (group === null || group.cwd !== cwd) {
      group = { cwd, actions: [] };
      children.push({
        type: "paragraph",
        children: [],
        position: child.position,
        data: {
          hName: "codex-git-actions",
          hProperties: { "data-git-cwd": cwd },
          hChildren: group.actions
        }
      });
    }
    group.actions.push({ type: "element", tagName: "codex-git-action", properties, children: [] });
  }

  // Only siblings already parsed as flow directives are replaced by block paragraphs.
  node.children = children as typeof node.children;
}
