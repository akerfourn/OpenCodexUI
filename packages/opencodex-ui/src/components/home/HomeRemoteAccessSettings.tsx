import {
  Button, Checkbox, Dialog, DialogActions, DialogContent, DialogTitle, FormControlLabel, Stack, Switch, TextField, Typography
} from "@mui/material";
import { observer } from "mobx-react-lite";
import { useEffect, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";

import type { RemoteAccessRequest, RemoteAccessState } from "@open-codex-ui/opencodex-protocol";
import type { RootStore } from "../../stores/RootStore";

/** Shows the public pairing challenge and asks for local consent before connecting the daemon. */
export function HomeRemoteAccessSettings({ store }: { store: RootStore }) {
  const { t } = useTranslation();
  const [state, setState] = useState<RemoteAccessState | null>(null);
  const [relayUrl, setRelayUrl] = useState("");
  const [label, setLabel] = useState("OpenCodexUI");
  const [autoConnect, setAutoConnect] = useState(false);
  const [busy, setBusy] = useState(false);
  const [confirmUnpair, setConfirmUnpair] = useState(false);

  useEffect(() => {
    if (busy) return;
    let active = true;
    let reading = false;

    /** Polls only while the settings page is open and a read is not pending. */
    async function refresh(): Promise<void> {
      if (reading) return;
      reading = true;
      try {
        const next = await store.request<RemoteAccessState>({ type: "remoteAccess.read" });
        if (active) setState(next);
      } catch {
        // The shared request boundary handles application errors.
      } finally {
        reading = false;
      }
    }

    void refresh();
    const timer = window.setInterval(() => void refresh(), 2500);
    return () => {
      active = false;
      window.clearInterval(timer);
    };
  }, [store, busy]);

  /** Applies a control action with the daemon's confirmed state. */
  async function send(request: RemoteAccessRequest): Promise<void> {
    if (busy) return;
    setBusy(true);
    try {
      setState(await store.request<RemoteAccessState>(request));
      setConfirmUnpair(false);
    } catch {
      // The shared request boundary handles application errors.
    } finally {
      setBusy(false);
    }
  }

  /** Starts pairing the server address and public label entered by the user. */
  function startPairing(event: FormEvent<HTMLFormElement>): void {
    event.preventDefault();
    void send({ type: "remoteAccess.begin", relayUrl: relayUrl.trim(), label: label.trim() });
  }

  /** Saves the startup preference or retains it locally for the pending activation. */
  function changeAutoConnect(enabled: boolean): void {
    if (state?.paired) void send({ type: "remoteAccess.autoConnect", enabled });
    else setAutoConnect(enabled);
  }

  if (state === null) return null;
  const { connection, pending, paired, sharedProjectIds } = state;
  const isRevoked = connection === "revoked" || connection === "replaced";
  const projects = store.projectsStore.projects.filter((project) => project.sourceId !== null);
  const projectControl = projects.length === 0
    ? <Typography variant="body2" color="text.secondary">{t("remoteAccess.noShareableProjects")}</Typography>
    : projects.map((project) => (
      <FormControlLabel key={project.id} label={project.displayName ?? project.defaultName}
        control={<Checkbox size="small" disabled={busy || isRevoked}
          checked={sharedProjectIds?.includes(project.id) ?? false}
          onChange={(_, enabled) => void send({ type: "remoteAccess.shareProject", projectId: project.id, enabled })} />}
      />
    ));
  const isConnectingOrOnline = connection === "online" || connection === "connecting" || connection === "reconnecting";
  const connectionAction: RemoteAccessRequest = isConnectingOrOnline
    ? { type: "remoteAccess.disconnect" } : { type: "remoteAccess.connect" };
  const connectionLabel = isConnectingOrOnline ? t("remoteAccess.disconnect") : t("remoteAccess.connect");
  const pendingStatus = pending?.unavailable ? t("remoteAccess.relayUnavailable") : t("remoteAccess.waiting");
  const autoOption = (
    <FormControlLabel
      control={<Switch disabled={busy} checked={paired?.autoConnect ?? autoConnect}
        onChange={(_, enabled) => changeAutoConnect(enabled)} />}
      label={t("remoteAccess.autoConnect")}
    />
  );
  const setupContent = (
    <Stack component="form" spacing={1.5} onSubmit={startPairing}>
      <TextField required size="small" type="url" disabled={busy} label={t("remoteAccess.relayUrl")}
        value={relayUrl} onChange={(event) => setRelayUrl(event.target.value)} />
      <TextField required size="small" disabled={busy} label={t("remoteAccess.deviceName")}
        value={label} onChange={(event) => setLabel(event.target.value)} slotProps={{ htmlInput: { maxLength: 64 } }} />
      <Button type="submit" variant="contained" disabled={busy} sx={{ alignSelf: "flex-start" }}>
        {t("remoteAccess.pair")}
      </Button>
    </Stack>
  );
  const pairedContent = paired === null ? null : (
    <>
      <Typography variant="body2">{t("remoteAccess.binding", { account: paired.account, relay: paired.relayUrl })}</Typography>
      <Typography variant="body2" role="status">{t(`remoteAccess.connection.${connection}`)}</Typography>
      {autoOption}
      <Stack direction="row" spacing={1} useFlexGap sx={{ flexWrap: "wrap" }}>
        <Button type="button" disabled={busy} variant="outlined" onClick={() => void send(connectionAction)}>
          {connectionLabel}
        </Button>
        <Button type="button" disabled={busy} onClick={() => setConfirmUnpair(true)}>
          {t("remoteAccess.unpair")}
        </Button>
      </Stack>
      <Stack component="fieldset" spacing={0.5} sx={{ border: 0, m: 0, p: 0 }}>
        <Typography component="legend" variant="subtitle2">{t("remoteAccess.sharedProjects")}</Typography>
        <Typography variant="body2" color="text.secondary">{t("remoteAccess.sharingDescription")}</Typography>
        {projectControl}
      </Stack>
    </>
  );
  const approvalContent = pending?.account ? (
    <>
      <Typography variant="body2">{t("remoteAccess.approved", { account: pending.account })}</Typography>
      <Button type="button" variant="contained" disabled={busy}
        onClick={() => void send({ type: "remoteAccess.activate", enabled: autoConnect })}>
        {t("remoteAccess.activate")}
      </Button>
    </>
  ) : <Typography variant="body2" role="status">{pendingStatus}</Typography>;
  const pendingContent = pending === null ? null : (
    <>
      <Typography variant="body2">{t("remoteAccess.enterCode")}</Typography>
      <Typography variant="h6" component="p" sx={{ fontFamily: "monospace" }}>{pending.userCode}</Typography>
      {autoOption}
      <Stack direction="row" spacing={1} useFlexGap sx={{ flexWrap: "wrap" }}>
        <Button type="button" onClick={() => store.openExternalLink(pending.relayUrl)}>
          {t("remoteAccess.openRelay")}
        </Button>
        <Button type="button" disabled={busy} onClick={() => void send({ type: "remoteAccess.cancel" })}>
          {t("remoteAccess.cancel")}
        </Button>
      </Stack>
      {approvalContent}
    </>
  );
  const content = pairedContent ?? pendingContent ?? setupContent;

  return (
    <Stack spacing={1.25} sx={{ border: 1, borderColor: "divider", borderRadius: 1, p: 2 }}>
      <Typography variant="h6" component="h3">{t("remoteAccess.title")}</Typography>
      {content}
      <Dialog open={confirmUnpair} onClose={() => setConfirmUnpair(false)}>
        <DialogTitle>{t("remoteAccess.unpair")}</DialogTitle>
        <DialogContent>{t("remoteAccess.unpairConfirm")}</DialogContent>
        <DialogActions>
          <Button type="button" disabled={busy} onClick={() => setConfirmUnpair(false)}>
            {t("remoteAccess.cancel")}
          </Button>
          <Button type="button" color="error" disabled={busy}
            onClick={() => void send({ type: "remoteAccess.unpair" })}>
            {t("remoteAccess.unpair")}
          </Button>
        </DialogActions>
      </Dialog>
    </Stack>
  );
}

export const HomeRemoteAccessSettingsX = observer(HomeRemoteAccessSettings);
