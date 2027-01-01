import { createReader, readerLink } from "/reader.js";

const feedback = document.querySelector("#feedback");
const login = document.querySelector("#login");
const logout = document.querySelector("#logout");
const devices = document.querySelector("#devices");
const list = document.querySelector("#instances");
const pairCode = document.querySelector("#pair-code");
const confirmation = document.querySelector("#confirmation");
let authenticated = false;
let awaitingCode = null;
let refreshId = 0;
let renderedInstances = null;

/** Performs a same-origin API request with a bounded wait. */
async function request(path, method = "GET", data = undefined, wait = 6000) {
  return fetch(`/api/v1/${path}`, {
    method,
    body: data === undefined ? undefined : JSON.stringify(data),
    headers: data === undefined ? undefined : { "Content-Type": "application/json" },
    signal: AbortSignal.timeout(wait)
  });
}

/** Announces the result of a user action beside the relevant forms. */
function announce(message = "") {
  feedback.textContent = message;
  feedback.hidden = message === "";
}

/** Shows the proper screen and clears device details when the session ends. */
function showSession(signedIn) {
  authenticated = signedIn;
  login.hidden = signedIn;
  logout.hidden = !signedIn;
  devices.hidden = !signedIn || reader.isOpen();
  if (!signedIn) {
    reader.setInstances(null);
    list.replaceChildren();
    renderedInstances = null;
    clearConfirmation();
  }
}

const reader = createReader({
  request,
  onNavigate(open) {
    devices.hidden = !authenticated || open;
    document.querySelector("main > h1").hidden = open;
  },
  onUnauthenticated() {
    showSession(false);
    announce("Reconnecte-toi pour consulter les conversations.");
  }
});

/** Discards the pending browser confirmation when the typed code changes. */
function clearConfirmation() {
  awaitingCode = null;
  confirmation.hidden = true;
}

/** Shows only the instances returned by the currently authenticated session. */
function showInstances(instances) {
  reader.setInstances(instances);
  const fingerprint = JSON.stringify(instances);
  if (renderedInstances === fingerprint) return;
  renderedInstances = fingerprint;
  const entries = instances.map(instance => {
    const row = document.createElement("li");
    const details = document.createElement("div");
    const label = document.createElement("p");
    label.className = "device-name";
    label.textContent = instance.label;
    const status = document.createElement("p");
    status.className = instance.online ? "device-status online" : "device-status";
    status.textContent = instance.online ? "En ligne" : "Hors ligne";
    if (instance.online && !instance.chatAvailable) {
      status.textContent = "En ligne · mise à jour requise pour le chat";
    }
    const revoke = document.createElement("button");
    revoke.type = "button";
    revoke.className = "secondary";
    revoke.textContent = "Révoquer";
    revoke.setAttribute("aria-label", `Révoquer ${instance.label}`);
    revoke.addEventListener("click", () => revokeInstance(instance));
    details.append(label, status);
    const actions = document.createElement("div");
    actions.className = "device-actions";
    if (instance.online && instance.chatAvailable) {
      const chats = document.createElement("a");
      chats.className = "button-link";
      chats.href = readerLink(instance.id);
      chats.textContent = "Conversations";
      actions.append(chats);
    }
    actions.append(revoke);
    row.append(details, actions);
    return row;
  });
  list.replaceChildren(...entries);
  document.querySelector("#empty").hidden = entries.length !== 0;
}

/** Applies the latest presence read, preserving a more recent login or logout. */
async function refreshInstances() {
  const id = ++refreshId;
  const response = await request("instances");
  if (id !== refreshId) return;
  if (response.status === 401) {
    showSession(false);
    return;
  }
  if (!response.ok) throw new Error("Cannot read instances");
  const instances = await response.json();
  if (id === refreshId) {
    showSession(true);
    showInstances(instances);
  }
}

/** Signs in using the access key provisioned by the relay administrator. */
async function signIn(event) {
  event.preventDefault();
  const form = event.currentTarget;
  const button = form.querySelector('button[type="submit"]');
  button.disabled = true;
  announce();
  try {
    const values = new FormData(form);
    const response = await request("session", "POST", {
      name: values.get("account").trim(),
      accessKey: values.get("accessKey").trim()
    });
    form.elements.accessKey.value = "";
    if (!response.ok) {
      announce(response.status === 401 ? "Compte ou clé incorrecte." : "Connexion indisponible.");
      return;
    }
    await refreshInstances();
  } catch {
    announce("Relais indisponible. Réessaie dans un instant.");
  } finally {
    button.disabled = false;
  }
}

/** Presents the instance name before the user allows access to this account. */
async function previewCode(event) {
  event.preventDefault();
  const button = event.currentTarget.querySelector('button[type="submit"]');
  const userCode = pairCode.value.trim();
  clearConfirmation();
  button.disabled = true;
  announce();
  try {
    const response = await request("approve/preview", "POST", { userCode });
    if (!response.ok) {
      announce("Ce code est indisponible. Vérifie le code ou renouvelle-le dans OpenCodexUI.");
      return;
    }
    const device = await response.json();
    if (pairCode.value.trim() !== userCode) return;
    awaitingCode = userCode;
    document.querySelector("#pair-label").textContent = device.label;
    confirmation.hidden = false;
  } catch {
    announce("Le relais ne répond pas.");
  } finally {
    button.disabled = false;
  }
}

/** Approves the displayed code and leaves the final activation to the desktop. */
async function approvePairing(event) {
  if (awaitingCode === null) return;
  const button = event.currentTarget;
  button.disabled = true;
  try {
    const response = await request("approve", "POST", { userCode: awaitingCode });
    if (!response.ok) {
      clearConfirmation();
      announce("Le code a expiré ou a déjà été utilisé.");
      return;
    }
    clearConfirmation();
    pairCode.value = "";
    announce("Code approuvé. Active l’accès depuis OpenCodexUI pour mettre le poste en ligne.");
  } catch {
    announce("Le relais ne répond pas.");
  } finally {
    button.disabled = false;
  }
}

/** Revokes the chosen instance and refreshes the account's device list. */
async function revokeInstance(instance) {
  if (!window.confirm(`Révoquer l’accès de « ${instance.label} » ?`)) return;
  try {
    const response = await request(`instances/${encodeURIComponent(instance.id)}`, "DELETE");
    if (!response.ok) throw new Error("Cannot revoke instance");
    await refreshInstances();
    announce("Accès révoqué.");
  } catch {
    announce("La révocation a échoué. Vérifie ta connexion et réessaie.");
  }
}

/** Ends the browser session even when a presence read is already in flight. */
async function signOut() {
  try {
    const response = await request("session", "DELETE");
    if (!response.ok && response.status !== 401) throw new Error("Cannot sign out");
    refreshId += 1;
    showSession(false);
    window.history.replaceState(null, "", "/");
    announce();
  } catch {
    announce("Le relais ne répond pas.");
  }
}

document.querySelector("#login-form").addEventListener("submit", signIn);
document.querySelector("#pair-form").addEventListener("submit", previewCode);
document.querySelector("#approve").addEventListener("click", approvePairing);
document.querySelector("#cancel").addEventListener("click", clearConfirmation);
pairCode.addEventListener("input", clearConfirmation);
logout.addEventListener("click", signOut);
refreshInstances().catch(() => {
  showSession(false);
  announce("Le relais ne répond pas.");
});
window.setInterval(() => {
  if (authenticated && document.visibilityState === "visible") {
    refreshInstances().catch(() => announce("Connexion au relais interrompue."));
  }
}, 4000);
