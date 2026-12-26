import { parseFileLink } from "../../stores/files/fileLinkTarget";
import { readQuotedDirectiveValue } from "./codexDirectives";

export type CodexGitDirectiveKind =
  | "git-stage"
  | "git-commit"
  | "git-create-branch"
  | "git-push"
  | "git-create-pr";

export interface CodexGitDirective {
  kind: CodexGitDirectiveKind;
  cwd: string;
  branch?: string;
  url?: string;
  isDraft?: boolean;
}

interface CodexReviewDirective {
  kind: "code-comment";
  title: string;
  body: string;
  file: string;
  start?: number;
  end?: number;
}

export type CodexBlockDirective = CodexGitDirective | CodexReviewDirective;
type AttributeValue = string | number;
type Attributes = Readonly<Record<string, AttributeValue | undefined>>;

const reviewPattern = /^::code-comment\{([^\r\n]*)\}[\t ]*$/u;
const gitPattern =
  /^::(git-stage|git-commit|git-create-branch|git-push|git-create-pr)\{((?:"[^"\r\n]*"|'[^'\r\n]*'|[^"'\r\n}])*)\}[\t ]*/u;
const controlCharacters = /[\u0000-\u001f\u007f]/u;

/** Identifies the standalone directive form before Markdown and math normalization. */
export function isCodexBlockDirectiveLine(line: string): boolean {
  return reviewPattern.test(line) || gitPattern.test(line);
}

/** Accepts a review comment or a complete line of Git notices. */
export function parseCodexBlockDirectives(line: string): CodexBlockDirective[] | null {
  const review = reviewPattern.exec(line)?.[1];
  if (review !== undefined) {
    const attributes = readAttributes(review, false);
    const directive = attributes === null ? null : readReviewDirective(attributes);
    return directive === null ? null : [directive];
  }

  const actions: CodexGitDirective[] = [];
  let remaining = line;
  while (remaining.length > 0) {
    const match = gitPattern.exec(remaining);
    const payload = match?.[2];
    if (match === null || payload === undefined) return null;
    const attributes = readAttributes(payload, true);
    const action = attributes === null ? null : readGitAction(match[1] as CodexGitDirectiveKind, attributes);
    if (action === null) return null;
    actions.push(action);
    remaining = remaining.slice(match[0].length);
  }
  return actions.length === 0 ? null : actions;
}

/** Validates the reported repository and the optional pull request destination. */
function readGitAction(kind: CodexGitDirectiveKind, attributes: Attributes): CodexGitDirective | null {
  const cwd = readText(attributes.cwd);
  if (cwd === null || controlCharacters.test(cwd)) return null;
  const branch = readText(attributes.branch);
  if (branch !== null && controlCharacters.test(branch)) return null;
  if ((kind === "git-create-branch" || kind === "git-create-pr") && branch === null) return null;
  if (kind !== "git-create-pr") return { kind, cwd, branch: branch ?? undefined };
  return {
    kind,
    cwd,
    branch: branch ?? undefined,
    url: readPullRequestUrl(attributes.url),
    isDraft: attributes.isDraft === "true"
  };
}

/** Reads space- or comma-separated attributes and rejects duplicate keys. */
function readAttributes(source: string, isGit: boolean): Attributes | null {
  const attributes: Record<string, AttributeValue> = Object.create(null);
  const input = source.trim();
  let index = 0;

  while (index < input.length) {
    const key = /^([a-zA-Z][\w-]*)[\t ]*=[\t ]*/u.exec(input.slice(index));
    const name = key?.[1];
    if (key === null || name === undefined || Object.hasOwn(attributes, name)) return null;

    const value = readAttributeValue(input, index + key[0].length, name, isGit);
    if (value === null) return null;
    attributes[name] = value.value;
    index = value.end;
    if (index === input.length) break;

    const delimiter = /^(?:[\t ]*,[\t ]*|[\t ]+)/u.exec(input.slice(index));
    if (delimiter === null) return null;
    index += delimiter[0].length;
  }

  return attributes;
}

/** Keeps Git paths literal and accepts display flags as unquoted values. */
function readAttributeValue(
  source: string,
  start: number,
  name: string,
  isGit: boolean
): { value: AttributeValue; end: number } | null {
  const tail = source.slice(start);
  const isPathAttribute = name === "file" || name === "cwd";
  const isWindowsPath = isPathAttribute && /^['"](?:[A-Za-z]:[\\/]|[\\/]{2})/u.test(tail);
  const quoted = readQuotedDirectiveValue(source, start, !isGit && !isWindowsPath);
  if (quoted !== null) return quoted;
  if (isGit) {
    const unquoted = /^[^\t ,'"}]+/u.exec(tail)?.[0];
    return unquoted === undefined ? null : { value: unquoted, end: start + unquoted.length };
  }

  const numeric = /^-?\d+(?:\.\d+)?(?=[\t ,]|$)/u.exec(tail);
  if (numeric === null) return null;
  const value = Number(numeric[0]);
  if (!Number.isFinite(value)) return null;
  return { value, end: start + numeric[0].length };
}

/** Accepts web destinations only and ignores unsafe optional PR links. */
function readPullRequestUrl(value: AttributeValue | undefined): string | undefined {
  const url = readText(value);
  if (url === null || controlCharacters.test(url) || !/^https?:\/\//iu.test(url)) return undefined;
  try {
    const parsed = new URL(url);
    if (parsed.hostname.length === 0 || parsed.username !== "" || parsed.password !== "") return undefined;
    return parsed.href;
  } catch {
    return undefined;
  }
}

/** Reads a non-empty text field from a directive. */
function readText(value: AttributeValue | undefined): string | null {
  if (typeof value !== "string") return null;
  const text = value.trim();
  return text.length > 0 ? text : null;
}

/** Distinguishes an omitted line number from an invalid one. */
function readLine(value: AttributeValue | undefined): number | undefined | null {
  if (value === undefined) return undefined;
  if (typeof value === "string" && !/^\d+$/u.test(value)) return null;
  const line = Number(value);
  return Number.isSafeInteger(line) && line > 0 ? line : null;
}

/** Validates the local file reference and line range before rendering a review link. */
function readReviewDirective(attributes: Attributes): CodexReviewDirective | null {
  let title = readText(attributes.title);
  const body = readText(attributes.body);
  const file = readText(attributes.file);
  if (title === null || body === null || file === null || controlCharacters.test(file)) return null;

  const location = parseFileLink(file);
  if (location === null || location.path.length === 0 || controlCharacters.test(location.path)) return null;

  const start = readLine(attributes.start ?? location.line);
  const end = readLine(attributes.end);
  if (start === null || end === null || (end !== undefined && (start === undefined || end < start))) return null;

  const priority = String(attributes.priority);
  if (/^[0-3]$/u.test(priority) && !/^\[P[0-3]\]/iu.test(title)) title = `[P${priority}] ${title}`;
  return { kind: "code-comment", title, body, file: location.path, start, end };
}
