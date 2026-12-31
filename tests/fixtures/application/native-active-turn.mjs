/** Starts a controlled turn and waits for steering before producing a reflection summary. */
export function startActiveTurn({ thread, turnId, input, clientId, requestId, pending, send }) {
  const approvalId = `${turnId}-approval`;
  const turn = {
    id: turnId,
    status: "inProgress",
    startedAt: 1_800_000_000,
    items: [{ type: "userMessage", id: `${turnId}-user`, clientId, content: input }]
  };
  thread.status = { type: "active" };
  pending.set(approvalId, { thread, turn, requestId, snapshot: { approvalId, steers: 0 } });
  send({ method: "turn/started", params: { threadId: thread.id, turn } });
}

/** Advances the fixture at explicit client requests to keep snapshot assertions deterministic. */
export function steerActiveTurn({ thread, turn, snapshot }, input, clientId, send) {
  snapshot.steers += 1;
  const scope = { threadId: thread.id, turnId: turn.id };
  const user = { type: "userMessage", id: `${turn.id}-steer-${snapshot.steers}`, clientId, content: input };
  turn.items.push(user);
  send({ method: "item/started", params: { ...scope, item: user } });
  send({ method: "item/completed", params: { ...scope, item: user } });
  send({ method: "item/completed", params: { ...scope, item: user } });

  const reasoningId = `${turn.id}-reasoning`;
  const summaryScope = { ...scope, itemId: reasoningId };
  if (snapshot.steers === 1) {
    const reasoning = { type: "reasoning", id: reasoningId, summary: [], content: [] };
    turn.items.push(reasoning);
    send({ method: "item/started", params: { ...scope, item: reasoning } });
    send({ method: "item/reasoning/summaryTextDelta", params: {
      ...summaryScope, summaryIndex: 1, delta: "Je vérifie "
    } });
    for (const delta of ["J’examine ", "le plan."]) {
      send({ method: "item/reasoning/summaryTextDelta", params: {
        ...summaryScope, summaryIndex: 0, delta
      } });
    }
    send({ method: "item/reasoning/textDelta", params: {
      ...summaryScope, contentIndex: 0, delta: "détail interne de la fixture"
    } });
    return;
  }

  const reasoning = turn.items.find((item) => item.id === reasoningId);
  reasoning.summary = ["J’examine le plan.", "Je vérifie le contexte."];
  reasoning.content = ["détail interne de la fixture"];
  send({ method: "item/completed", params: { ...scope, item: reasoning } });

  const itemId = `${turn.id}-assistant`;
  const firstText = "Début ";
  turn.items.push({ type: "agentMessage", id: itemId, text: "Début de réponse. Suite finale." });
  send({ method: "item/started", params: {
    ...scope, item: { type: "agentMessage", id: itemId, text: firstText }
  } });
  for (const delta of [firstText, "de réponse."]) {
    send({ method: "item/agentMessage/delta", params: { ...scope, itemId, delta } });
  }
  send({ id: snapshot.approvalId, method: "item/commandExecution/requestApproval", params: {
    ...scope, command: "fixture", availableDecisions: ["decline"]
  } });
}
