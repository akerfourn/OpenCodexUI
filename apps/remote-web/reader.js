import { applyReplay, createTranscript, prependHistory } from "/transcript.mjs";
import * as chatTurnStructure from "/chat-turn-structure.mjs";
import { createTurnRenderer } from "/reader-turns.mjs";
import { createCommandDialog } from "/reader-command.mjs";

/** Provides reloadable navigation without putting chat content in browser storage. */
export function readerLink(instance, project, thread) {
  const route = new URLSearchParams({ instance });
  if (project) route.set("project", project);
  if (thread) route.set("thread", thread);
  return `#${route}`;
}

/** Owns one visible reader and ignores replies belonging to a previous screen. */
export function createReader({ request, onNavigate, onUnauthenticated }) {
  const panel = document.querySelector("#reader");
  const back = document.querySelector("#reader-back");
  const location = document.querySelector("#reader-location");
  const title = document.querySelector("#reader-title");
  const status = document.querySelector("#reader-status");
  const list = document.querySelector("#reader-list");
  const more = document.querySelector("#reader-more");
  const transcript = document.querySelector("#transcript");
  const commandDialog = createCommandDialog(readCommandDetails);
  const turns = createTurnRenderer(transcript, chatTurnStructure, commandDialog.open);
  let instances = null;
  let current = null;
  let timer = null;

  /** Loads the screen named in the URL after the relay confirms the session. */
  function navigate() {
    const hash = window.location.hash;
    const route = new URLSearchParams(hash.slice(1));
    const instance = instances?.get(route.get("instance"));
    if (instance && current?.hash === hash) return;
    window.clearTimeout(timer);
    commandDialog.close();
    current = null;
    list.replaceChildren();
    turns.clear();
    more.hidden = true;
    panel.hidden = !instance;
    onNavigate(Boolean(instance));
    if (!instance) return;

    const project = route.get("project");
    const thread = project ? route.get("thread") : null;
    current = {
      hash, instance, project, thread, data: null, offset: null, busy: false, listed: new Set(),
      commandDetailsShared: false
    };
    location.textContent = instance.label;
    title.textContent = thread ? "Conversation" : project ? "Conversations" : "Projets partagés";
    title.focus({ preventScroll: true });
    window.scrollTo(0, 0);
    setStatus("Chargement…");
    void load(current);
  }

  /** Verifies that a response still belongs to the active screen before using its data. */
  async function read(view, payload) {
    const response = await request(`instances/${encodeURIComponent(view.instance.id)}/chat`, "POST", payload, 10000);
    if (view !== current) return null;
    if (response.status === 401) {
      onUnauthenticated();
      return null;
    }
    if (!response.ok) throw Object.assign(new Error("Chat read failed."), { status: response.status });
    const data = await response.json();
    return view === current ? data : null;
  }

  /** Requests one command through the same instance and conversation scope as the reader. */
  async function readCommandDetails(turnId, itemId) {
    const view = current;
    if (!view?.commandDetailsShared) return null;
    return read(view, { op: "commandDetails", projectId: view.project, threadId: view.thread, turnId, itemId });
  }

  /** Applies new consent immediately, including to a dialog that is already open. */
  function updateCommandSharing(view, response) {
    const enabled = response.commandDetailsShared === true;
    if (view.commandDetailsShared === enabled) return false;
    view.commandDetailsShared = enabled;
    if (!enabled) commandDialog.close();
    return true;
  }

  /** Loads the catalogue or applies the next revision of the visible conversation. */
  async function load(view) {
    if (view !== current || view.busy) return;
    view.busy = true;
    let delay = 0;
    try {
      if (view.thread) {
        await updateConversation(view);
        delay = view.data?.activeTurnId ? 1000 : 2200;
      } else {
        await loadCatalogue(view);
      }
    } catch (error) {
      if (view === current) delay = showError(error);
    } finally {
      view.busy = false;
      if (view === current && delay > 0) schedule(view, delay);
    }
  }

  /** Lists server-verified projects or one page from the selected project. */
  async function loadCatalogue(view) {
    const response = await read(view, view.project
      ? { op: "threads", projectId: view.project, offset: view.offset }
      : { op: "projects" });
    if (!response) return;
    if (view.project) {
      title.textContent = response.projectName;
      for (const chat of response.threads) {
        const href = readerLink(view.instance.id, view.project, chat.id);
        if (!view.listed.has(chat.id)) {
          appendLink(list, chat.title || "Conversation", href);
          view.listed.add(chat.id);
        }
      }
      view.offset = response.nextOffset;
      more.hidden = view.offset === null;
      more.textContent = "Autres conversations";
      setStatus(list.childElementCount === 0 ? "Aucune conversation dans ce projet." : "");
    } else {
      list.replaceChildren();
      for (const project of response) appendLink(list, project.name, readerLink(view.instance.id, project.id));
      setStatus(response.length === 0 ? "Choisis les projets à partager dans OpenCodexUI, sur le poste." : "");
    }
  }

  /** Opens from a snapshot, then follows the daemon's ordered revisions. */
  async function updateConversation(view) {
    const position = view.data?.position;
    const target = { projectId: view.project, threadId: view.thread };
    const body = position ? { op: "follow", after: position, ...target } : { op: "open", ...target };
    const response = await read(view, body);
    if (!response) return;
    const commandSharingChanged = updateCommandSharing(view, response);
    const initiallyEmpty = view.data === null;
    const followEnd = nearEnd();
    if (response.kind === "snapshot") {
      if (response.title) title.textContent = response.title;
      view.data = createTranscript(response);
      renderConversation(view);
    } else {
      const applied = applyReplay(view.data, response.events);
      if (applied === "reload") {
        view.data.position = null;
        if (commandSharingChanged) renderConversation(view);
        return;
      }
      if (applied === "changed" || commandSharingChanged) renderConversation(view);
      else turns.refreshClock();
    }
    const active = view.data.turns.get(view.data.activeTurnId);
    setStatus(conversationStatus(active, view.data.approvals.size));
    if (view.commandDetailsShared) void commandDialog.refresh();
    if (initiallyEmpty || followEnd) scrollToEnd();
  }

  /** Renders the transcript and keeps the older-page action aligned with its cursor. */
  function renderConversation(view) {
    turns.render(view.data, view.commandDetailsShared);
    more.hidden = !view.data.cursor;
    more.textContent = "Messages précédents";
  }

  /** Loads an earlier page without moving the reader away from the previous first message. */
  async function loadMore() {
    const view = current;
    if (!view || view.busy) return;
    more.disabled = true;
    try {
      if (view.thread) {
        if (!view.data?.cursor) return;
        view.busy = true;
        const page = await read(view, {
          op: "older", projectId: view.project, threadId: view.thread, cursor: view.data.cursor
        });
        if (!page) return;
        updateCommandSharing(view, page);
        const anchor = transcript.firstElementChild;
        const previousTop = anchor?.getBoundingClientRect().top;
        prependHistory(view.data, page);
        renderConversation(view);
        if (anchor && previousTop !== undefined) {
          window.scrollBy(0, anchor.getBoundingClientRect().top - previousTop);
        }
      } else {
        await load(view);
      }
    } catch (error) {
      if (view === current) showError(error);
    } finally {
      more.disabled = false;
      view.busy = false;
      if (view === current && view.thread) schedule(view, 1000);
    }
  }

  /** Stops reading when access has ended, and retries transient losses. */
  function showError(error) {
    switch (error.status) {
      case 404:
        commandDialog.close();
        list.replaceChildren();
        turns.clear();
        more.hidden = true;
        if (current) current.data = null;
        setStatus("Ce contenu n’est plus partagé.");
        return 0;
      case 409:
        setStatus("Mets OpenCodexUI à jour sur ce poste.");
        return 0;
      case 413:
        setStatus("Cette page de conversation dépasse la taille maximale.");
        return 0;
      case 429:
        setStatus("Le relais est occupé. Nouvelle tentative en cours…");
        return 5000;
      default:
        setStatus("Connexion au poste interrompue. Reconnexion en cours…");
        return 2500;
    }
  }

  /** Polls only the visible page and always waits for the previous read to finish. */
  function schedule(view, delay) {
    window.clearTimeout(timer);
    if (document.visibilityState === "visible") {
      timer = window.setTimeout(() => void load(view), delay);
    }
  }

  /** Keeps accessibility announcements quiet while the status has the same value. */
  function setStatus(message) {
    if (status.textContent !== message) status.textContent = message;
  }

  back.addEventListener("click", () => {
    if (!current) return;
    if (current.thread) window.location.hash = readerLink(current.instance.id, current.project);
    else if (current.project) window.location.hash = readerLink(current.instance.id);
    else window.location.hash = "";
  });
  more.addEventListener("click", loadMore);
  window.addEventListener("hashchange", navigate);
  document.addEventListener("visibilitychange", () => {
    if (current?.thread && document.visibilityState === "visible") schedule(current, 0);
  });

  return {
    isOpen: () => current !== null,
    setInstances(value) {
      instances = value === null ? null : new Map(value.map(instance => [instance.id, instance]));
      navigate();
    }
  };
}

/** Adds a plain-text navigation label from the daemon catalogue. */
function appendLink(list, label, href) {
  const row = document.createElement("li");
  const link = document.createElement("a");
  link.textContent = label;
  link.href = href;
  row.append(link);
  list.append(row);
}

/** Reflects approvals and the active turn even before its first text fragment. */
function conversationStatus(active, approvals) {
  if (approvals > 0) return "Approbation en attente sur le poste.";
  if (!active) return "";
  if (active.items.some(item => item.role === "assistant" && item.phase !== "commentary" && item.content.trim())) {
    return "Réponse en cours…";
  }
  return "En cours de réflexion…";
}

/** Recognizes readers who are following the end of the conversation. */
function nearEnd() {
  return document.documentElement.scrollHeight - window.scrollY - window.innerHeight < 120;
}

/** Keeps a reader following the end after content has finished laying out. */
function scrollToEnd() {
  window.requestAnimationFrame(() => window.scrollTo(0, document.documentElement.scrollHeight));
}
