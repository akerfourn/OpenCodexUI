import type { Root, RootContent, Text } from "mdast";
import { parseCodexDirectives } from "./codexDirectives";

/** Replaces complete text hints only; code, links and unknown directives stay unchanged. */
export function remarkCodexDirectives() {
  return (tree: Root, file: { value: unknown }): void => {
    visit(tree, String(file.value));
  };
}

/** Visits phrasing text without touching literal code or existing interactive links. */
function visit(node: Root | RootContent, source: string): void {
  if (node.type === "link" || node.type === "linkReference" || !("children" in node)) return;
  const children: RootContent[] = [];
  for (const child of joinCitationLinks(node.children, source)) {
    if (child.type !== "text") {
      visit(child, source);
      children.push(child);
      continue;
    }
    const original = source.slice(child.position?.start.offset, child.position?.end.offset);
    if (original.includes("\\:codex-")) {
      children.push(child);
      continue;
    }
    let offset = 0;
    for (const directive of parseCodexDirectives(child.value)) {
      if (directive.start > offset) children.push({ type: "text", value: child.value.slice(offset, directive.start) });
      children.push({ type: "text", value: directive.label, data: {
        hName: "codex-directive",
        hProperties: { "data-codex-kind": directive.kind, "data-codex-value": directive.value },
        hChildren: [{ type: "text", value: directive.label }]
      } } as Text);
      offset = directive.end;
    }
    if (offset === 0) children.push(child);
    else if (offset < child.value.length) children.push({ type: "text", value: child.value.slice(offset) });
  }
  // Node types restrict children differently; the replacement preserves phrasing structure.
  node.children = children as typeof node.children;
}

/** Restores a complete citation split by GFM's bare URL recognition. */
function joinCitationLinks(nodes: readonly RootContent[], source: string): RootContent[] {
  const joined: RootContent[] = [];
  for (let index = 0; index < nodes.length; index += 1) {
    const node = nodes[index];
    if (node === undefined) continue;
    const before = joined.at(-1);
    const after = nodes[index + 1];
    const text = mergeCitationLink(before, node, after, source);
    if (text === null) {
      joined.push(node);
      continue;
    }
    joined.pop();
    joined.push(text);
    if (after?.type === "text") index += 1;
  }
  return joined;
}

/** Joins adjacent text only when the bare URL belongs to a valid citation. */
function mergeCitationLink(
  before: RootContent | undefined,
  node: RootContent,
  after: RootContent | undefined,
  source: string
): Text | null {
  if (before?.type !== "text" || node.type !== "link" || !before.position || !node.position) return null;
  const url = source.slice(node.position.start.offset, node.position.end.offset);
  if (!/^https?:\/\//i.test(url)) return null;
  const start = before.value.lastIndexOf(":codex-file-citation");
  if (start === -1) return null;
  const tail = after?.type === "text" ? after : null;
  const suffix = tail?.value ?? "";
  const prefix = before.value.slice(start);
  const fragment = prefix + url + suffix;
  const citation = parseCodexDirectives(fragment)[0];
  if (citation?.kind !== "file-citation" || citation.start !== 0 || citation.end <= prefix.length
    || !/^https?:\/\//i.test(citation.value)) return null;
  return {
    type: "text",
    value: before.value + url + suffix,
    position: { start: before.position.start, end: tail?.position?.end ?? node.position.end }
  };
}
