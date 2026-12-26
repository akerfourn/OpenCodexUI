import { parseFileLink } from "../../stores/files/fileLinkTarget";
import { readQuotedDirectiveValue } from "./codexDirectives";

export type CodexGitDirectiveKind = "git-stage" | "git-commit" | "git-push";

interface CodexGitDirective {
  kind: CodexGitDirectiveKind;
  cwd: string;
  branch?: string;
}

interface CodexReviewDirective {
  kind: "code-comment";
  title: string;
  body: string;
  file: string;
  start?: number;
  end?: number;
}

type CodexBlockDirective = CodexGitDirective | CodexReviewDirective;
type AttributeValue = string | number;
type Attributes = Readonly<Record<string, AttributeValue | undefined>>;

const blockPattern = /^::(code-comment|git-stage|git-commit|git-push)\{([^\r\n]*)\}[\t ]*$/u;
const controlCharacters = /[\u0000-\u001f\u007f]/u;

/** Identifies the standalone directive form before Markdown and math normalization. */
export function isCodexBlockDirectiveLine(line: string): boolean {
  return blockPattern.test(line);
}

/** Accepts the observed review and Git directives with their validated display fields. */
export function parseCodexBlockDirective(line: string): CodexBlockDirective | null {
  const match = blockPattern.exec(line);
  const payload = match?.[2];
  if (match === null || payload === undefined) return null;

  const attributes = readAttributes(payload);
  if (attributes === null) return null;
  if (match[1] === "code-comment") return readReviewDirective(attributes);

  const cwd = readText(attributes.cwd);
  if (cwd === null || controlCharacters.test(cwd)) return null;
  return {
    kind: match[1] as CodexGitDirectiveKind,
    cwd,
    branch: readText(attributes.branch) ?? undefined
  };
}

/** Reads space- or comma-separated attributes and rejects duplicate keys. */
function readAttributes(source: string): Attributes | null {
  const attributes: Record<string, AttributeValue> = Object.create(null);
  const input = source.trim();
  let index = 0;

  while (index < input.length) {
    const key = /^([a-zA-Z][\w-]*)[\t ]*=[\t ]*/u.exec(input.slice(index));
    const name = key?.[1];
    if (key === null || name === undefined || Object.hasOwn(attributes, name)) return null;

    const value = readAttributeValue(input, index + key[0].length, name);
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

/** Keeps native Windows paths literal and accepts numeric attributes used by review findings. */
function readAttributeValue(
  source: string,
  start: number,
  name: string
): { value: AttributeValue; end: number } | null {
  const tail = source.slice(start);
  const isPathAttribute = name === "file" || name === "cwd";
  const isWindowsPath = isPathAttribute && /^['"](?:[A-Za-z]:[\\/]|[\\/]{2})/u.test(tail);
  const quoted = readQuotedDirectiveValue(source, start, !isWindowsPath);
  if (quoted !== null) return quoted;

  const numeric = /^-?\d+(?:\.\d+)?(?=[\t ,]|$)/u.exec(tail);
  if (numeric === null) return null;
  const value = Number(numeric[0]);
  if (!Number.isFinite(value)) return null;
  return { value, end: start + numeric[0].length };
}

/** Reads a non-empty quoted field from a directive. */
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
