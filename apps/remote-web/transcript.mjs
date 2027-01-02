/** Keeps one timeline per open conversation, keyed by daemon turn and item IDs. */
export function createTranscript(page) {
  const turns = new Map(page.history.turns.map(turn => [turn.id, readTurn(turn)]));
  const { snapshot } = page;
  if (snapshot.recentCompletedTurn) {
    saveCompleted(turns, snapshot.recentCompletedTurn);
  }
  if (snapshot.turn) turns.set(snapshot.turn.id, readTurn(snapshot.turn));
  return {
    turns,
    activeTurnId: snapshot.turn?.id ?? null,
    approvals: new Set(snapshot.pendingApprovals),
    position: snapshot.position,
    cursor: page.history.nextCursor
  };
}

/** Prepends older history without replacing newer versions of already known turns. */
export function prependHistory(transcript, page) {
  transcript.turns = new Map([
    ...page.turns.map(turn => [turn.id, readTurn(turn)]),
    ...transcript.turns
  ]);
  transcript.cursor = page.nextCursor;
}

/** Applies a contiguous replay and requests a snapshot if any prerequisite is missing. */
export function applyReplay(transcript, events) {
  let changed = false;
  for (const { position, change, activity } of events) {
    const previous = transcript.position;
    if (position.streamId !== previous.streamId || position.revision > previous.revision + 1) return "reload";
    if (position.revision <= previous.revision) continue;
    if (activity) {
      if (!applyItem(transcript.turns, activity.turnId, activity.item)) return "reload";
      changed = true;
    } else if (change) {
      if (!applyChange(transcript, change)) return "reload";
      changed = true;
    }
    transcript.position = position;
  }
  return changed ? "changed" : "unchanged";
}

/** Applies the public changes for a single revision. */
function applyChange(transcript, change) {
  switch (change.kind) {
    case "started":
      transcript.turns.set(change.turn.id, readTurn(change.turn));
      transcript.activeTurnId = change.turn.id;
      return true;
    case "completed":
      saveCompleted(transcript.turns, change.turn);
      if (transcript.activeTurnId === change.turn.id) transcript.activeTurnId = null;
      return true;
    case "item":
      return applyItem(transcript.turns, change.turnId, change.item);
    case "text":
      return appendText(transcript.turns, change);
    case "approval":
      transcript.approvals.add(change.approvalId);
      return true;
    case "approvalResolved":
      transcript.approvals.delete(change.approvalId);
      return true;
    case "closed":
      transcript.activeTurnId = null;
      transcript.approvals.clear();
      return true;
    default:
      return false;
  }
}

/** Retains the historical transcript if the live completion only carried status. */
function saveCompleted(turns, turn) {
  const current = turns.get(turn.id);
  const completed = readTurn(turn);
  if (completed.items.length === 0 && current) {
    completed.items = current.items.map(item => item.running ? { ...item, running: false } : item);
  }
  turns.set(turn.id, completed);
}

/** Replaces a streamed item in its original position. */
function applyItem(turns, turnId, item) {
  const turn = turns.get(turnId);
  if (!turn) return false;
  const items = [...turn.items];
  const index = items.findIndex(previous => previous.id === item.id);
  const next = readItem(item);
  if (index === -1) items.push(next);
  else items[index] = next;
  turns.set(turnId, { ...turn, items });
  return true;
}

/** Applies a delta only after the item's full value has been seen. */
function appendText(turns, { turnId, itemId, delta, phase }) {
  const turn = turns.get(turnId);
  const index = turn?.items.findIndex(item => item.id === itemId) ?? -1;
  if (index < 0) return false;
  const items = [...turn.items];
  const item = items[index];
  const next = { ...item, content: item.content + delta };
  if (phase != null) next.phase = phase;
  items[index] = next;
  turns.set(turnId, { ...turn, items });
  return true;
}

/** Reconstructs activity order while accepting text-only turns from older desktops. */
function readTurn({ items: messages, activities = [], ...turn }) {
  const items = [];
  let nextActivity = 0;
  for (let index = 0; index <= messages.length; index += 1) {
    while (activities[nextActivity]?.before === index) {
      items.push(readItem(activities[nextActivity].item));
      nextActivity += 1;
    }
    if (index < messages.length) items.push(readItem(messages[index]));
  }
  return { ...turn, items };
}

/** Adapts the original summary role to the desktop transcript structure. */
function readItem(item) {
  if (item.role === "reasoning") return { ...item, role: "activity", kind: "reasoning" };
  return item;
}
