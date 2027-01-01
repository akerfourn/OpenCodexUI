/** Keeps one timeline per open conversation, keyed by daemon turn and item IDs. */
export function createTranscript(page) {
  const turns = new Map(page.history.turns.map(turn => [turn.id, turn]));
  const { snapshot } = page;
  if (snapshot.recentCompletedTurn) {
    saveCompleted(turns, snapshot.recentCompletedTurn);
  }
  if (snapshot.turn) turns.set(snapshot.turn.id, snapshot.turn);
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
    ...page.turns.map(turn => [turn.id, turn]),
    ...transcript.turns
  ]);
  transcript.cursor = page.nextCursor;
}

/** Applies a contiguous replay and requests a snapshot if any prerequisite is missing. */
export function applyReplay(transcript, events) {
  let changed = false;
  for (const { position, change } of events) {
    const previous = transcript.position;
    if (position.streamId !== previous.streamId || position.revision > previous.revision + 1) return "reload";
    if (position.revision <= previous.revision) continue;
    if (change) {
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
      transcript.turns.set(change.turn.id, change.turn);
      transcript.activeTurnId = change.turn.id;
      return true;
    case "completed":
      saveCompleted(transcript.turns, change.turn);
      if (transcript.activeTurnId === change.turn.id) transcript.activeTurnId = null;
      return true;
    case "item":
      return applyItem(transcript.turns.get(change.turnId), change.item);
    case "text":
      return appendText(transcript.turns.get(change.turnId), change.itemId, change.delta);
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
  const items = turn.items.length === 0 && current ? current.items : turn.items;
  turns.set(turn.id, { ...turn, items });
}

/** Replaces a streamed item in its original position. */
function applyItem(turn, item) {
  if (!turn) return false;
  const index = turn.items.findIndex(previous => previous.id === item.id);
  if (index === -1) turn.items.push(item);
  else turn.items[index] = item;
  return true;
}

/** Applies a delta only after the item's full value has been seen. */
function appendText(turn, id, delta) {
  const item = turn?.items.find(candidate => candidate.id === id);
  if (!item) return false;
  item.content += delta;
  return true;
}
