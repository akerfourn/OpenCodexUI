import {
  Button, Dialog, DialogActions, DialogContent, DialogTitle, FormControlLabel,
  LinearProgress, Stack, Switch, Typography
} from "@mui/material";
import { useId, type ChangeEvent, type ReactNode } from "react";
import { useTranslation } from "react-i18next";

import type { RootStore } from "../../stores/RootStore";
import { useRemoteAccess } from "../remoteAccess/useRemoteAccess";

interface ProjectOptionsDialogProps {
  store: RootStore;
  projectId: string;
  projectName: string;
  sourceId: string;
  onClose(): void;
}

/** Edits the sharing decision for the selected project and its source. */
export function ProjectOptionsDialog({
  store, projectId, projectName, sourceId, onClose
}: ProjectOptionsDialogProps) {
  const { t } = useTranslation();
  const titleId = useId();
  const { state, isLoading, isUpdating, send } = useRemoteAccess(store);
  const isExclusionMode = state?.sharingMode === "allExceptExcluded";
  const isShared = state?.sharedProjectIds?.includes(projectId) ?? false;

  /** Converts the mode-specific control to an explicit share or revoke action. */
  function changeSharing(_event: ChangeEvent<HTMLInputElement>, checked: boolean): void {
    const enabled = isExclusionMode ? !checked : checked;
    void send({ type: "remoteAccess.shareProject", projectId, sourceId, enabled });
  }

  let sharingControl: ReactNode = null;
  if (isLoading) {
    sharingControl = <LinearProgress aria-label={t("remoteAccess.sharingMode")} />;
  } else if (state?.paired === null) {
    sharingControl = <Typography variant="body2">{t("remoteAccess.pairToShare")}</Typography>;
  } else if (state?.connection === "revoked" || state?.connection === "replaced") {
    sharingControl = <Typography variant="body2">{t(`remoteAccess.connection.${state.connection}`)}</Typography>;
  } else if (state !== null) {
    const label = isExclusionMode ? t("remoteAccess.excludeProject") : t("remoteAccess.shareProject");
    const checked = isExclusionMode ? !isShared : isShared;
    sharingControl = (
      <FormControlLabel
        label={label}
        control={<Switch disabled={isUpdating} checked={checked} onChange={changeSharing} />}
      />
    );
  }

  return (
    <Dialog open fullWidth maxWidth="xs" onClose={onClose} aria-labelledby={titleId}>
      <DialogTitle id={titleId}>{t("project.options")}</DialogTitle>
      <DialogContent dividers>
        <Stack spacing={1.5}>
          <Typography variant="subtitle2">{projectName}</Typography>
          {sharingControl}
        </Stack>
      </DialogContent>
      <DialogActions>
        <Button type="button" onClick={onClose}>{t("remoteAccess.closeOptions")}</Button>
      </DialogActions>
    </Dialog>
  );
}
