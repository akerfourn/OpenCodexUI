import { formatMessage } from "./reader-format.mjs";

const ACTIVE_HISTORY_LIMIT = 5;
const activityLabels = new Map([
  ["plan", "Plan"],
  ["commandExecution", "Commande"],
  ["fileChange", "Modification de fichiers"],
  ["mcpToolCall", "Outil MCP"],
  ["dynamicToolCall", "Appel d’outil"],
  ["webSearch", "Recherche web"],
  ["imageView", "Lecture d’image"],
  ["imageGeneration", "Génération d’image"],
  ["collabAgentToolCall", "Sous-agent"],
  ["subAgentActivity", "Sous-agent"],
  ["enteredReviewMode", "Entrée en mode review"],
  ["exitedReviewMode", "Sortie du mode review"],
  ["contextCompaction", "Compression du contexte"],
  ["hookPrompt", "Hook"]
]);

/** Reuses unchanged turns and keeps open blocks in the reader during live updates. */
export function createTurnRenderer(container, { buildChatTurnStructure, formatReasoningDuration }, openCommand) {
  let views = new Map();
  let activeTurn = null;

  /** Draws the latest timeline in order, preserving earlier DOM nodes when a turn streams. */
  function render(transcript, commandDetailsShared = false) {
    const updated = new Map();
    let before = container.firstElementChild;
    for (const turn of transcript.turns.values()) {
      const isActive = turn.id === transcript.activeTurnId;
      const previous = views.get(turn.id);
      let view = previous;
      if (previous?.turn !== turn || previous.isActive !== isActive || previous.commandDetailsShared !== commandDetailsShared) {
        const structure = buildChatTurnStructure(turn);
        const isThinking = isActive && (structure.finalAnswer === null || structure.hasOpenSubTurn);
        const element = renderTurn(turn, structure.subTurns, isThinking, previous?.element,
          formatReasoningDuration, commandDetailsShared ? openCommand : undefined);
        const focused = document.activeElement;
        const segment = previous?.element.contains(focused) ? focused.closest("details") : null;
        container.insertBefore(element, before);
        previous?.element.remove();
        if (segment) restoreFocus(element, segment.dataset.key, focused);
        view = { turn, element, isActive, commandDetailsShared };
      } else if (view.element !== before) {
        container.insertBefore(view.element, before);
      }
      updated.set(turn.id, view);
      before = view.element.nextElementSibling;
    }

    for (const [id, view] of views) {
      if (!updated.has(id)) view.element.remove();
    }
    views = updated;
    activeTurn = views.get(transcript.activeTurnId) ?? null;
    refreshClock();
  }

  /** Updates only the running label when a poll brings no transcript changes. */
  function refreshClock() {
    const clock = activeTurn?.element.querySelector(".reasoning-running .reasoning-duration");
    if (!clock) return;
    const started = Date.parse(activeTurn.turn.startedAt);
    const duration = Number.isFinite(started) ? formatReasoningDuration(Date.now() - started) ?? "0 s" : null;
    const label = duration ? ` (${duration})` : "";
    if (clock.textContent !== label) clock.textContent = label;
  }

  /** Releases the previous conversation when navigating away or losing access. */
  function clear() {
    views.clear();
    activeTurn = null;
    container.replaceChildren();
  }

  return { render, clear, refreshClock };
}

/** Renders the ordered prompts, collapsible reflections, and answers of a single turn. */
function renderTurn(turn, subTurns, isThinking, previous, formatDuration, openCommand) {
  const section = document.createElement("section");
  section.className = "chat-turn";
  const blocks = new Map(
    Array.from(previous?.querySelectorAll("details.reasoning") ?? [], block => [block.dataset.key, block])
  );
  const segments = subTurns.length === 0 && isThinking
    ? [{ id: `subTurn:${turn.id}:empty`, userMessage: null, reasoningItems: [], assistantAnswer: null }]
    : subTurns;
  const readCommand = openCommand ? (itemId) => openCommand(turn.id, itemId) : undefined;
  for (const [index, segment] of segments.entries()) {
    const running = isThinking && index === segments.length - 1;
    const items = segment.reasoningItems.filter(item =>
      (item.role === "activity" && item.kind !== "reasoning") || item.content.trim().length > 0
    );
    if (segment.userMessage) section.append(renderMessage(segment.userMessage));
    if (running || items.length > 0) {
      section.append(renderReasoning(segment.id, items, running,
        formatDuration(turn.durationMs ?? null), blocks.get(segment.id), readCommand));
    }
    if (segment.assistantAnswer) section.append(renderMessage(segment.assistantAnswer));
  }
  if (turn.status === "failed") {
    const error = document.createElement("p");
    error.className = "muted";
    error.textContent = "Le tour a échoué sur le poste.";
    section.append(error);
  }
  return section;
}

/** Matches the prompt and steering bubbles of the desktop and keeps answers outside the block. */
function renderMessage(item) {
  const article = document.createElement("article");
  article.className = "message assistant-message";
  let label = "Codex";
  if (item.role === "user") {
    const steer = item.kind === "steer";
    label = steer ? "Précision envoyée pendant le tour" : "Ton message";
    article.className = steer ? "message user-message steer-message" : "message user-message";
  }
  article.setAttribute("aria-label", label);
  article.append(messageContent(item.content));
  return article;
}

/** Uses a native disclosure and lazily mounts the activities when it is opened. */
function renderReasoning(id, items, running, duration, previous, readCommand) {
  const details = document.createElement("details");
  details.className = running ? "reasoning reasoning-running" : "reasoning";
  details.dataset.key = id;
  const sameState = previous?.classList.contains("reasoning-running") === running;
  details.open = sameState ? previous.open : running;
  details.dataset.fullHistory = running && previous?.dataset.fullHistory === "true" ? "true" : "false";

  const summary = document.createElement("summary");
  const heading = document.createElement("span");
  heading.className = "reasoning-heading";
  heading.textContent = running ? "Réflexion en cours" : reasoningLabel(items);
  const time = document.createElement("span");
  time.className = "reasoning-duration";
  if (!running && duration) time.textContent = ` (${duration})`;
  heading.append(time);
  summary.append(heading);
  if (items.length > 0) {
    const count = document.createElement("span");
    count.className = "reasoning-count";
    count.textContent = `(${items.length})`;
    summary.append(count);
  }
  details.append(summary);

  details.addEventListener("toggle", mountDetails);
  mountDetails();

  /** Avoids formatting older, collapsed histories during live updates. */
  function mountDetails() {
    if (!details.open || details.childElementCount > 1 || items.length === 0) return;
    details.append(renderReasoningItems(items, running, details, readCommand));
  }
  return details;
}

/** Keeps the latest entries visible during a turn, with the full history one click away. */
function renderReasoningItems(items, running, details, readCommand) {
  const body = document.createElement("div");
  body.className = "reasoning-body";
  const list = document.createElement("ol");
  list.className = "reasoning-list";
  const renderEntry = (item) => renderActivity(item, readCommand);
  const limited = running && items.length > ACTIVE_HISTORY_LIMIT;
  if (!limited) {
    list.append(...items.map(renderEntry));
    body.append(list);
    return body;
  }

  const toggle = document.createElement("button");
  toggle.type = "button";
  toggle.className = "reasoning-history";
  toggle.addEventListener("click", () => {
    details.dataset.fullHistory = String(details.dataset.fullHistory !== "true");
    updateList();
  });
  body.append(toggle, list);
  updateList();
  return body;

  /** Refreshes the list without replacing its keyboard control. */
  function updateList() {
    const showAll = details.dataset.fullHistory === "true";
    toggle.textContent = showAll ? "Limiter l’historique" : `Afficher tout l’historique (${items.length})`;
    toggle.setAttribute("aria-expanded", String(showAll));
    const visible = showAll ? items : items.slice(-ACTIVE_HISTORY_LIMIT);
    list.replaceChildren(...visible.map(renderEntry));
  }
}

/** Displays activity categories even when they have no shareable detail. */
function renderActivity(item, readCommand) {
  const row = document.createElement("li");
  row.className = "reasoning-entry";
  if (item.role === "activity" && item.kind !== "reasoning") {
    const label = document.createElement("span");
    label.className = "activity-label";
    const activity = activityLabels.get(item.kind) ?? "Activité";
    label.textContent = item.running ? `${activity} en cours…` : activity;
    row.append(label);
    if (item.kind === "commandExecution" && readCommand) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "command-details-button";
      button.dataset.commandItem = item.id;
      button.textContent = "Détails";
      button.setAttribute("aria-label", "Détails de la commande");
      button.addEventListener("click", () => readCommand(item.id));
      row.append(button);
    }
  }
  if (item.content.trim().length > 0) row.append(messageContent(item.content));
  return row;
}

/** Uses the same vocabulary for reasoning, activities, and mixed blocks as the desktop. */
function reasoningLabel(items) {
  const hasReflection = items.some(item => item.role === "assistant" || item.kind === "reasoning");
  const hasActivity = items.some(item => item.role === "activity" && item.kind !== "reasoning");
  if (hasReflection && hasActivity) return "Réflexion et activités";
  return hasReflection ? "Réflexion" : "Activités";
}

/** Passes transcript text through the packaged Markdown formatter or the plain fallback. */
function messageContent(text) {
  const content = document.createElement("div");
  content.className = "message-content";
  formatMessage(content, text);
  return content;
}

/** Restores focus on the same timeline control after an update. */
function restoreFocus(turn, key, previous) {
  const block = Array.from(turn.querySelectorAll("details")).find(details => details.dataset.key === key);
  const commandItem = previous.dataset.commandItem;
  let control = null;
  if (commandItem !== undefined) {
    control = Array.from(block?.querySelectorAll(".command-details-button") ?? [])
      .find(button => button.dataset.commandItem === commandItem);
  } else if (previous.tagName === "BUTTON") {
    control = block?.querySelector(".reasoning-history");
  }
  (control ?? block?.querySelector("summary"))?.focus({ preventScroll: true });
}
