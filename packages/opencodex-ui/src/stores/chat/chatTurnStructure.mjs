// @ts-check

/** @typedef {import("@open-codex-ui/opencodex-protocol").OpenCodexTurnItem} TurnItem */

/**
 * One user-guidance segment with its reflection and answer.
 * @typedef {object} ChatSubTurn
 * @property {string} id
 * @property {TurnItem | null} userMessage
 * @property {TurnItem[]} reasoningItems
 * @property {TurnItem | null} assistantAnswer
 */

/**
 * @typedef {object} ChatTurnStructure
 * @property {ChatSubTurn[]} subTurns
 * @property {TurnItem | null} finalAnswer
 * @property {boolean} hasOpenSubTurn
 */

/**
 * Builds the same transcript segments for desktop and web.
 * @param {{ id: string, items: TurnItem[] }} turn
 * @returns {ChatTurnStructure}
 */
export function buildChatTurnStructure(turn) {
  const finalAnswers = findFinalAnswers(turn.items);
  const finalContents = new Set(finalAnswers.map((item) => normalizeContent(item.content)));
  /** @type {ChatSubTurn[]} */
  const subTurns = [];
  const seenUserIds = new Set();
  /** @type {ChatSubTurn | null} */
  let current = null;
  let orphanIndex = 0;

  for (const item of omitDuplicateCachedSteers(turn.items)) {
    if (item.role === "user") {
      if (seenUserIds.has(item.id)) continue;
      const user = seenUserIds.size > 0 && item.kind !== "steer" ? { ...item, kind: "steer" } : item;
      seenUserIds.add(item.id);
      current = createSubTurn(turn.id, subTurns.length, user.id, user);
      subTurns.push(current);
      continue;
    }

    const isAnswer = finalAnswers.includes(item);
    if (!isAnswer && !isReasoningItem(item, finalContents)) continue;

    if (current === null || (isAnswer && current.assistantAnswer !== null)) {
      current = createSubTurn(turn.id, subTurns.length, `orphan-${orphanIndex}`, null);
      subTurns.push(current);
      if (!isAnswer) orphanIndex += 1;
    }
    if (isAnswer) {
      if (current.userMessage === null) orphanIndex += 1;
      current.assistantAnswer = item;
    } else {
      current.reasoningItems.push(item);
    }
  }

  return {
    subTurns,
    finalAnswer: finalAnswers[finalAnswers.length - 1] ?? null,
    hasOpenSubTurn: subTurns.some((subTurn) => subTurn.assistantAnswer === null)
  };
}

/**
 * Pairs old local steer copies with Codex messages in the same turn.
 * @param {TurnItem[]} items
 */
function omitDuplicateCachedSteers(items) {
  if (!items.some(isCachedSteerCopy)) return items;

  /** @type {Map<string, number>} */
  const codexSteersByInput = new Map();
  const seenCodexUserIds = new Set();
  for (const item of items) {
    if (item.role !== "user" || isCachedSteerCopy(item) || seenCodexUserIds.has(item.id)) continue;

    const isPrompt = seenCodexUserIds.size === 0 && item.kind !== "steer";
    seenCodexUserIds.add(item.id);
    if (isPrompt) continue;

    const key = steerInputKey(item);
    codexSteersByInput.set(key, (codexSteersByInput.get(key) ?? 0) + 1);
  }

  const removedCopyIds = new Set();
  return items.filter((item) => {
    if (!isCachedSteerCopy(item)) return true;
    if (removedCopyIds.has(item.id)) return false;

    const key = steerInputKey(item);
    const matchingSteers = codexSteersByInput.get(key) ?? 0;
    if (matchingSteers === 0) return true;

    codexSteersByInput.set(key, matchingSteers - 1);
    removedCopyIds.add(item.id);
    return false;
  });
}

/**
 * Recognizes the synthetic IDs used by the legacy backend to persist steering.
 * @param {TurnItem} item
 */
function isCachedSteerCopy(item) {
  return item.role === "user" && item.kind === "steer" && /^steer-\d+-[a-f0-9]*$/u.test(item.id);
}

/**
 * Compares steer text and attachments without generated attachment IDs.
 * @param {TurnItem} item
 */
function steerInputKey(item) {
  const attachments = item.attachments?.map(({ kind, source, value }) => [kind, source, value]) ?? [];
  return JSON.stringify([item.content, attachments]);
}

/**
 * Uses explicit final phases first and falls back to the last unphased answer.
 * @param {TurnItem[]} items
 * @returns {TurnItem[]}
 */
function findFinalAnswers(items) {
  const explicit = items.filter((item) => item.role === "assistant" && item.phase === "final_answer");
  if (explicit.length > 0) return explicit;

  for (let index = items.length - 1; index >= 0; index -= 1) {
    const item = items[index];
    if (item?.role === "assistant" && item.phase !== "commentary") return [item];
  }
  return [];
}

/**
 * Groups commentary and visible activities before the answer in each segment.
 * @param {TurnItem} item
 * @param {Set<string>} finalContents
 */
function isReasoningItem(item, finalContents) {
  if (item.role === "activity") return !isEmptyReasoningActivity(item);
  if (item.role !== "assistant" || item.phase === "final_answer") return false;

  const content = normalizeContent(item.content);
  if (item.phase === "commentary" && finalContents.size > 0) {
    return content.length === 0 || !finalContents.has(content);
  }
  return content.length > 0;
}

/**
 * Anchors a segment to its user message or its order among orphan segments.
 * @param {string} turnId
 * @param {number} index
 * @param {string} anchor
 * @param {TurnItem | null} userMessage
 * @returns {ChatSubTurn}
 */
function createSubTurn(turnId, index, anchor, userMessage) {
  return {
    id: ["subTurn", turnId, anchor, index].join(":"),
    userMessage,
    reasoningItems: [],
    assistantAnswer: null
  };
}

/**
 * Normalizes text to recognize a commentary item repeated as the full answer.
 * @param {string} content
 */
function normalizeContent(content) {
  return content.trim().replace(/\s+/g, " ");
}

/**
 * Filters empty reasoning emitted as text or as a legacy JSON payload.
 * @param {TurnItem} item
 */
function isEmptyReasoningActivity(item) {
  if (item.kind !== "reasoning") return false;
  const content = item.content.trim();
  if (content.length === 0) return true;
  if (!content.startsWith("{")) return false;

  try {
    const payload = JSON.parse(content);
    return payload?.type === "reasoning" &&
      readReasoningText(payload.summary).length === 0 && readReasoningText(payload.content).length === 0;
  } catch {
    return false;
  }
}

/**
 * Reads display text from legacy reasoning segments.
 * @param {unknown} entries
 * @returns {string}
 */
function readReasoningText(entries) {
  if (!Array.isArray(entries)) return "";
  return entries.map(readReasoningSegmentText).join("").trim();
}

/**
 * Reads plain text and nested summary segments from a legacy payload.
 * @param {unknown} value
 * @returns {string}
 */
function readReasoningSegmentText(value) {
  if (typeof value === "string") return value;
  if (typeof value !== "object" || value === null || Array.isArray(value)) return "";
  if ("text" in value && typeof value.text === "string") return value.text;
  if ("type" in value && value.type === "reasoning") {
    const summary = "summary" in value ? readReasoningText(value.summary) : "";
    const content = "content" in value ? readReasoningText(value.content) : "";
    return summary + content;
  }
  return "";
}

/**
 * Formats the duration shown on the collapsible block.
 * @param {number | null} durationMs
 */
export function formatReasoningDuration(durationMs) {
  if (durationMs === null || !Number.isFinite(durationMs) || durationMs <= 0) return null;

  const totalSeconds = Math.max(1, Math.round(durationMs / 1000));
  const hours = Math.floor(totalSeconds / 3600);
  const minutes = Math.floor((totalSeconds % 3600) / 60);
  const seconds = totalSeconds % 60;
  const parts = [];
  if (hours > 0) parts.push(`${hours} h`);
  if (hours > 0 || minutes > 0) parts.push(`${minutes} min`);
  parts.push(`${seconds} s`);
  return parts.join(" ");
}
