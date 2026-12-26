/**
 * Builds and caches the expensive unified Markdown render tree.
 */
import { useContext, type ReactElement, type ReactNode } from "react";
import ReactMarkdown, { type Components } from "react-markdown";
import rehypeHighlight from "rehype-highlight";
import rehypeKatex, { type Options as RehypeKatexOptions } from "rehype-katex";
import remarkGfm from "remark-gfm";
import remarkMath from "remark-math";

import { MarkdownLink } from "./MarkdownLink";
import { InlineCode } from "./InlineCode";
import { PreBlock } from "./PreBlock";
import { getCachedMarkdownRender } from "./markdownRenderCache";
import { remarkCodexDirectives } from "./remarkCodexDirectives";
import { CodexDirectiveSpanX } from "./CodexDirectiveSpan";
import { MarkdownLinkContext } from "./MarkdownLinkContext";
import { transformMarkdownUrl } from "./markdownUrls";
import { ChatImage } from "./ChatImage";
import { MarkdownDiagramContext } from "./MarkdownDiagramContext";
import { ChatVisualization } from "./ChatVisualization";
import { CodexGitAction } from "./CodexGitAction";
import { CodexGitActions } from "./CodexGitActions";
import { CodexReviewComment } from "./CodexReviewComment";
import { remarkAssistantBlocks } from "./remarkAssistantBlocks";

export type MarkdownRenderVariant = "streaming" | "standard" | "highlighted";

export { MarkdownLinkContext, type MarkdownLinkContextValue } from "./MarkdownLinkContext";

const textRemarkPlugins = [remarkGfm, remarkCodexDirectives];
const highlightPlugin: [typeof rehypeHighlight, { plainText: string[] }] = [rehypeHighlight, { plainText: ["mermaid"] }];
const syntaxRehypePlugins = [highlightPlugin];
const remarkPlugins = [remarkGfm, remarkMath, remarkCodexDirectives];
const assistantRemarkPlugins = [...remarkPlugins, remarkAssistantBlocks];
const textAssistantRemarkPlugins = [...textRemarkPlugins, remarkAssistantBlocks];
const rehypeKatexOptions: RehypeKatexOptions = {
  strict: "ignore",
  trust: false
};
const katexPlugin: [typeof rehypeKatex, RehypeKatexOptions] = [
  rehypeKatex,
  rehypeKatexOptions
];
const mathRehypePlugins = [katexPlugin];
const highlightedRehypePlugins = [katexPlugin, highlightPlugin];
const plainRehypePlugins: [] = [];

const markdownComponents: Components & {
  "codex-directive": typeof CodexDirectiveSpanX;
  "codex-visualization": typeof ChatVisualization;
  "codex-review-comment": typeof CodexReviewComment;
  "codex-git-action": typeof CodexGitAction;
  "codex-git-actions": typeof CodexGitActions;
} = {
  "codex-directive": CodexDirectiveSpanX,
  "codex-visualization": ChatVisualization,
  "codex-review-comment": CodexReviewComment,
  "codex-git-action": CodexGitAction,
  "codex-git-actions": CodexGitActions,
  pre: PreBlock,
  code: InlineCode,
  a: ContextualMarkdownLink,
  img: ChatImage
};

/**
 * Builds a Markdown render tree and reuses completed trees across remounts.
 *
 * `react-markdown`'s synchronous renderer returns an immutable React tree after
 * running unified. Calling it here lets the bounded cache retain that parsed
 * tree while link actions remain resolved through the current React context.
 *
 * @param markdown Markdown source to render.
 * @param variant Rendering pipeline variant.
 * @param renderMath Whether to parse mathematical notation.
 * @param renderAssistantBlocks Whether to recognize completed assistant directives.
 * @returns React tree ready to mount.
 */
export function createMarkdownRenderTree(
  markdown: string,
  variant: MarkdownRenderVariant,
  renderMath = true,
  renderAssistantBlocks = false
): ReactElement {
  const plugins = renderMath ? remarkPlugins : textRemarkPlugins;
  const pluginsWithAssistantBlocks = renderMath ? assistantRemarkPlugins : textAssistantRemarkPlugins;
  const recognizesAssistantBlocks = renderAssistantBlocks && variant !== "streaming";
  const createTree = (): ReactElement => <MarkdownDiagramContext.Provider value={variant !== "streaming"}>
    {ReactMarkdown({
    remarkPlugins: recognizesAssistantBlocks ? pluginsWithAssistantBlocks : plugins,
    rehypePlugins: getRehypePlugins(variant, renderMath),
    components: markdownComponents,
    urlTransform: transformMarkdownUrl,
    children: markdown
    })}
  </MarkdownDiagramContext.Provider>;

  if (variant === "streaming") {
    return createTree();
  }

  return getCachedMarkdownRender(
    [variant, String(renderMath), String(recognizesAssistantBlocks), markdown].join("\u0000"),
    markdown.length,
    createTree
  );
}

/**
 * Resolves the rehype pipeline for one render state.
 *
 * @param variant Rendering pipeline variant.
 * @returns Rehype plugins used by the renderer.
 */
function getRehypePlugins(variant: MarkdownRenderVariant, renderMath: boolean) {
  if (!renderMath) return variant === "highlighted" ? syntaxRehypePlugins : plainRehypePlugins;
  if (variant === "streaming") {
    return plainRehypePlugins;
  }

  return variant === "highlighted"
    ? highlightedRehypePlugins
    : mathRehypePlugins;
}

type ContextualMarkdownLinkProps = {
  href?: string;
  children?: ReactNode;
};

/**
 * Resolves link behavior at mount time instead of capturing it in the cache.
 *
 * @param props Link properties produced by react-markdown.
 * @returns Context-aware Markdown link.
 */
function ContextualMarkdownLink({
  href,
  children
}: ContextualMarkdownLinkProps) {
  const context = useContext(MarkdownLinkContext);

  if (context === null) {
    return <>{children}</>;
  }

  return (
    <MarkdownLink
      href={href}
      requireModifiedClick={context.requireModifiedClick}
      onOpenLink={context.onOpenLink}
    >
      {children}
    </MarkdownLink>
  );
}
