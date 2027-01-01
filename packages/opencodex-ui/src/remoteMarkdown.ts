import ReactMarkdown, { type Options } from "react-markdown";
import remarkGfm from "remark-gfm";
import type { ReactElement } from "react";

/** Shares the CommonMark and GFM parser while each interface owns its presentation and actions. */
export function renderChatMarkdown(
  markdown: string,
  { remarkPlugins, ...options }: Omit<Options, "children"> = {}
): ReactElement {
  return ReactMarkdown({ ...options, children: markdown, remarkPlugins: [remarkGfm, ...(remarkPlugins ?? [])] });
}
