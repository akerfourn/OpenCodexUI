const statuses = new Map([
  ["inProgress", "En cours"],
  ["completed", "Terminée"],
  ["failed", "Échec"],
  ["declined", "Refusée"]
]);

/** Loads one command only while its read-only dialog is open. */
export function createCommandDialog(read) {
  const dialog = document.querySelector("#reader-command");
  const closeButton = document.querySelector("#command-close");
  const status = document.querySelector("#command-status");
  const body = document.querySelector("#command-body");
  const command = document.querySelector("#command-text");
  const metadata = document.querySelector("#command-metadata");
  const output = document.querySelector("#command-output");
  const truncated = document.querySelector("#command-output-truncated");
  let selected = null;

  /** Loads details associated with the selected turn and command. */
  function open(turnId, itemId) {
    selected = { turnId, itemId, pending: false, finished: false };
    clear();
    status.textContent = "Chargement…";
    dialog.showModal();
    void refresh();
  }

  /** Refreshes live output alongside the conversation and ignores a retired selection. */
  async function refresh() {
    const selection = selected;
    if (!selection || selection.pending || selection.finished) return;
    selection.pending = true;
    try {
      const details = await read(selection.turnId, selection.itemId);
      if (selection !== selected || details === null) return;
      selection.finished = details.running !== true;
      show(details);
    } catch (error) {
      if (selection !== selected) return;
      selection.finished = error.status === 404 || error.status === 409;
      if (selection.finished) clear();
      status.textContent = "Les détails de cette commande sont indisponibles.";
    } finally {
      selection.pending = false;
    }
  }

  /** Displays local paths and output as selectable text. */
  function show(details) {
    status.textContent = "";
    command.textContent = details.command ?? "Commande indisponible.";
    const duration = details.durationMs == null ? null : `${details.durationMs.toLocaleString("fr-FR")} ms`;
    const fields = [
      ["Dossier de travail", details.cwd],
      ["État", statuses.get(details.status) ?? (details.running ? "En cours" : null)],
      ["Code de retour", details.exitCode],
      ["Durée", duration]
    ];
    metadata.replaceChildren();
    for (const [name, value] of fields) {
      if (value == null || value === "") continue;
      const label = document.createElement("dt");
      const text = document.createElement("dd");
      label.textContent = name;
      text.textContent = String(value);
      metadata.append(label, text);
    }
    truncated.hidden = !details.outputTruncated;
    const text = details.output || (details.running ? "En attente de la sortie…" : "Aucune sortie disponible.");
    if (output.textContent !== text) {
      const followEnd = output.scrollHeight - output.scrollTop - output.clientHeight < 16;
      output.textContent = text;
      if (followEnd) output.scrollTop = output.scrollHeight;
    }
    body.hidden = false;
  }

  /** Drops sensitive details when the dialog is closed or the grant ends. */
  function clear() {
    body.hidden = true;
    command.textContent = "";
    metadata.replaceChildren();
    output.textContent = "";
    status.textContent = "";
  }

  /** Discards the selection before cancelling any late response. */
  function close() {
    selected = null;
    clear();
    if (dialog.open) dialog.close();
  }

  closeButton.addEventListener("click", close);
  dialog.addEventListener("close", () => {
    if (!dialog.open) close();
  });
  return { open, refresh, close };
}
