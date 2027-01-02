import {
  Button, Dialog, DialogActions, DialogContent, DialogTitle, FormControl, FormControlLabel,
  FormLabel, Radio, RadioGroup, Stack, Switch, TextField, Typography
} from "@mui/material";
import { useId, useState, type ChangeEvent, type FormEvent } from "react";
import { useTranslation } from "react-i18next";

import type { RemoteAccessRequest } from "@open-codex-ui/opencodex-protocol";
import type { RootStore } from "../../stores/RootStore";
import { useRemoteAccess } from "../remoteAccess/useRemoteAccess";

/** Shows the public pairing challenge and asks for local consent before connecting the daemon. */
export function HomeRemoteAccessSettings({ store }: { store: RootStore }) {
  const { t } = useTranslation();
  const { state, isUpdating: busy, send: updateRemoteAccess } = useRemoteAccess(store, 2500);
  const [relayUrl, setRelayUrl] = useState("");
  const [label, setLabel] = useState("OpenCodexUI");
  const [autoConnect, setAutoConnect] = useState(false);
  const [confirmUnpair, setConfirmUnpair] = useState(false);
  const commandDetailsHintId = useId();

  /** Closes the confirmation after the daemon has revoked the pairing. */
  async function unpair(): Promise<void> {
    if (await updateRemoteAccess({ type: "remoteAccess.unpair" })) {
      setConfirmUnpair(false);
    }
  }

  /** Starts pairing the server address and public label entered by the user. */
  function startPairing(event: FormEvent<HTMLFormElement>): void {
    event.preventDefault();
    void updateRemoteAccess({ type: "remoteAccess.begin", relayUrl: relayUrl.trim(), label: label.trim() });
  }

  /** Saves the startup preference or retains it locally for the pending activation. */
  function changeAutoConnect(enabled: boolean): void {
    if (state?.paired) void updateRemoteAccess({ type: "remoteAccess.autoConnect", enabled });
    else setAutoConnect(enabled);
  }

  /** Sends an explicit mode choice for the currently paired account. */
  function changeSharingMode(_event: ChangeEvent<HTMLInputElement>, mode: string): void {
    if (mode === "selected" || mode === "allExceptExcluded") {
      void updateRemoteAccess({ type: "remoteAccess.setSharingMode", mode });
    }
  }

  /** Applies consent to share read-only command details for the current pairing. */
  function changeCommandDetailsSharing(_event: ChangeEvent<HTMLInputElement>, enabled: boolean): void {
    void updateRemoteAccess({ type: "remoteAccess.setCommandDetailsSharing", enabled });
  }

  if (state === null) return null;
  const { connection, pending, paired, sharingMode } = state;
  const isRevoked = connection === "revoked" || connection === "replaced";
  const sharingHint = sharingMode === "allExceptExcluded"
    ? <Typography variant="body2" color="text.secondary">{t("remoteAccess.newProjectsShared")}</Typography>
    : null;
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
        <Button type="button" disabled={busy} variant="outlined"
          onClick={() => void updateRemoteAccess(connectionAction)}>
          {connectionLabel}
        </Button>
        <Button type="button" disabled={busy} onClick={() => setConfirmUnpair(true)}>
          {t("remoteAccess.unpair")}
        </Button>
      </Stack>
      <FormControl component="fieldset" disabled={busy || isRevoked}>
        <FormLabel component="legend">{t("remoteAccess.sharingMode")}</FormLabel>
        <RadioGroup name="remote-project-sharing-mode" value={sharingMode ?? "selected"} onChange={changeSharingMode}>
          <FormControlLabel value="selected" control={<Radio size="small" />}
            label={t("remoteAccess.shareSelected")} />
          <FormControlLabel value="allExceptExcluded" control={<Radio size="small" />}
            label={t("remoteAccess.shareAllExceptExcluded")} />
        </RadioGroup>
        <Typography variant="body2" color="text.secondary">{t("remoteAccess.manageProjectSharing")}</Typography>
        {sharingHint}
      </FormControl>
      <Stack>
        <FormControlLabel
          control={<Switch disabled={busy || isRevoked} checked={state.shareCommandDetails === true}
            onChange={changeCommandDetailsSharing}
            slotProps={{ input: { role: "switch", "aria-describedby": commandDetailsHintId } }} />}
          label={t("remoteAccess.shareCommandDetails")}
        />
        <Typography id={commandDetailsHintId} variant="body2" color="text.secondary">
          {t("remoteAccess.shareCommandDetailsHint")}
        </Typography>
      </Stack>
    </>
  );
  const approvalContent = pending?.account ? (
    <>
      <Typography variant="body2">{t("remoteAccess.approved", { account: pending.account })}</Typography>
      <Button type="button" variant="contained" disabled={busy}
        onClick={() => void updateRemoteAccess({ type: "remoteAccess.activate", enabled: autoConnect })}>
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
        <Button type="button" disabled={busy} onClick={() => void updateRemoteAccess({ type: "remoteAccess.cancel" })}>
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
            onClick={() => void unpair()}>
            {t("remoteAccess.unpair")}
          </Button>
        </DialogActions>
      </Dialog>
    </Stack>
  );
}
