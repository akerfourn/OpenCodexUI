import type { Properties } from "hast";
import type { CompileContext, Extension as MarkdownExtension } from "mdast-util-from-markdown";
import type { Code, Extension, State, Token, Tokenizer } from "micromark-util-types";
import type {} from "remark-parse";
import type { Processor } from "unified";

import { readVisualizationFilePath } from "../../stores/files/chatVisualizationLoader";
import { isCodexBlockDirectiveLine, parseCodexBlockDirectives, type CodexBlockDirective } from "./codexBlockDirectives";
import { groupCodexGitActions } from "./groupCodexGitActions";

declare module "micromark-util-types" {
  interface TokenTypeMap {
    codexAssistantBlock: "codexAssistantBlock";
  }
}

interface VisualizationReference {
  path: string;
  scope?: "thread";
  title?: string;
  mode?: "wide";
}

const markerStart = 0xe200;
const colon = 0x3a;
const markerPattern = /^\uE200visualize\uE202(.+)\uE201[\t ]*$/u;
const threadVisualizationPattern = /^::codex-inline-vis\{[\t ]*file="([^"\r\n]+)"[\t ]*\}[\t ]*$/u;

/** Preserves directive payloads during math delimiter normalization. */
export function isAssistantBlockLine(line: string): boolean {
  const content = line.trimStart();
  return markerPattern.test(content) || threadVisualizationPattern.test(content) || isCodexBlockDirectiveLine(content);
}

/** Registers standalone assistant directives without decoding their contents as Markdown. */
export function remarkAssistantBlocks(this: Processor): typeof groupCodexGitActions {
  const data = this.data();
  const construct = { tokenize: tokenizeAssistantBlock };
  const syntax: Extension = { flow: { [markerStart]: construct, [colon]: construct } };
  const markdown: MarkdownExtension = { exit: { codexAssistantBlock: exitAssistantBlock } };
  (data.micromarkExtensions ??= []).push(syntax);
  (data.fromMarkdownExtensions ??= []).push(markdown);
  return groupCodexGitActions;
}

/** Accepts a single complete marker and rolls back to normal Markdown on invalid input. */
const tokenizeAssistantBlock: Tokenizer = function (effects, ok, nok) {
  const context = this;
  let token: Token;
  return start;

  /** Starts a visualization reference or a double-colon directive. */
  function start(code: Code): State | undefined {
    token = effects.enter("codexAssistantBlock");
    if (code === colon) {
      effects.consume(code);
      return expectSecondColon;
    }
    return readLine(code);
  }

  /** Leaves single-colon lines to the normal Markdown parser. */
  function expectSecondColon(code: Code): State | undefined {
    if (code !== colon) return nok(code);
    return readLine(code);
  }

  /** Bounds an individual marker without consuming the following line. */
  function readLine(code: Code): State | undefined {
    // Micromark reserves codes below -2 for CR, LF and CRLF.
    if (code === null || code < -2) {
      effects.exit("codexAssistantBlock");
      return (readBlocks(context.sliceSerialize(token)) === null ? nok : ok)(code);
    }
    if (context.now().offset - token.start.offset >= 8192) return nok(code);
    effects.consume(code);
    return readLine;
  }
};

/** Emits a validated block mapped to an OpenCodexUI component. */
function exitAssistantBlock(this: CompileContext, token: Token): void {
  const blocks = readBlocks(this.sliceSerialize(token));
  if (blocks === null) return;
  for (const data of blocks) {
    this.enter({ type: "paragraph", children: [], data }, token);
    this.exit(token);
  }
}

interface AssistantBlockData {
  hName: string;
  hProperties: Properties;
}

/** Maps complete markers to plain properties in the Markdown tree. */
function readBlocks(line: string): AssistantBlockData[] | null {
  const reference = parseReference(line);
  if (reference !== null) {
    return [{
      hName: "codex-visualization",
      hProperties: {
        "data-visualization-path": reference.path,
        "data-visualization-scope": reference.scope,
        "data-visualization-title": reference.title,
        "data-visualization-mode": reference.mode
      }
    }];
  }
  return parseCodexBlockDirectives(line)?.map(directiveBlock) ?? null;
}

/** Exposes validated review and Git fields to their respective components. */
function directiveBlock(directive: CodexBlockDirective): AssistantBlockData {
  if (directive.kind === "code-comment") {
    return {
      hName: "codex-review-comment",
      hProperties: {
        "data-review-title": directive.title,
        "data-review-body": directive.body,
        "data-review-file": directive.file,
        "data-review-start": directive.start,
        "data-review-end": directive.end
      }
    };
  }
  return {
    hName: "codex-git-action",
    hProperties: {
      "data-git-kind": directive.kind,
      "data-git-cwd": directive.cwd,
      "data-git-branch": directive.branch,
      "data-git-url": directive.url,
      "data-git-is-draft": directive.isDraft === true ? "true" : undefined
    }
  };
}

/** Checks the wire payload before creating any component or file request. */
function parseReference(line: string): VisualizationReference | null {
  const file = threadVisualizationPattern.exec(line)?.[1];
  if (file !== undefined) {
    if (!/\.html$/iu.test(file) || readVisualizationFilePath(file) !== file) return null;
    return { path: file, scope: "thread" };
  }

  const payload = markerPattern.exec(line)?.[1];
  if (payload === undefined) return null;

  let parsed: unknown;
  try {
    parsed = JSON.parse(payload);
  } catch {
    return null;
  }
  if (parsed === null || typeof parsed !== "object" || !("path" in parsed)
    || typeof parsed.path !== "string" || readVisualizationFilePath(parsed.path) === null) return null;

  const title = "title" in parsed && typeof parsed.title === "string" ? parsed.title.trim() : undefined;
  const mode = "mode" in parsed && parsed.mode === "wide" ? "wide" : undefined;
  return { path: parsed.path.trim(), title, mode };
}
