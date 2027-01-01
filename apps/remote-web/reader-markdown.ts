import { renderToStaticMarkup } from "react-dom/server";
import { renderChatMarkdown } from "@open-codex-ui/opencodex-ui/src/remoteMarkdown";

const transcriptElements = [
  "p", "h1", "h2", "h3", "h4", "h5", "h6",
  "em", "strong", "del", "br", "hr", "code", "pre", "blockquote",
  "ul", "ol", "li", "table", "thead", "tbody", "tr", "th", "td"
];

/** Renders the shared Markdown syntax as inert, escaped formatting for the browser reader. */
export function formatMessage(element: HTMLElement, content: string): void {
  const tree = renderChatMarkdown(content, {
    skipHtml: true,
    allowedElements: transcriptElements,
    unwrapDisallowed: true
  });
  element.innerHTML = renderToStaticMarkup(tree);
}
