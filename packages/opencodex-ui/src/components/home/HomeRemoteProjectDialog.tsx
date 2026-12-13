import { Button, Dialog, DialogActions, DialogContent, DialogTitle, TextField } from "@mui/material";
import { useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";

interface HomeRemoteProjectDialogProps {
  mode: "open" | "create";
  sourceName: string;
  onSubmit(path: string): Promise<boolean>;
  onClose(): void;
}

/** Opens a path in the chosen remote source and preserves the input if the request fails. */
export function HomeRemoteProjectDialog({ mode, sourceName, onSubmit, onClose }: HomeRemoteProjectDialogProps) {
  const { t } = useTranslation();
  const [path, setPath] = useState("");
  const [isSubmitting, setSubmitting] = useState(false);
  const canSubmit = !isSubmitting && path.trim().length > 0;
  const title = mode === "open" ? t("home.addExistingProject") : t("home.addBlankProject");
  const submitLabel = mode === "open" ? t("home.openPath") : t("home.createPath");

  /** Sends an explicit path through the application request boundary. */
  async function handleSubmit(event: FormEvent<HTMLFormElement>): Promise<void> {
    event.preventDefault();
    if (!canSubmit) return;
    setSubmitting(true);
    const opened = await onSubmit(path.trim());
    setSubmitting(false);
    if (opened) onClose();
  }

  return (
    <Dialog open fullWidth maxWidth="sm" onClose={isSubmitting ? undefined : onClose}>
      <form onSubmit={handleSubmit}>
        <DialogTitle>{title}</DialogTitle>
        <DialogContent>
          <TextField autoFocus fullWidth margin="normal" label={t("home.projectPath")}
            helperText={sourceName} disabled={isSubmitting} value={path}
            onChange={(event) => setPath(event.target.value)} />
        </DialogContent>
        <DialogActions>
          <Button disabled={isSubmitting} onClick={onClose}>{t("home.cloneCancel")}</Button>
          <Button type="submit" variant="contained" disabled={!canSubmit}>{submitLabel}</Button>
        </DialogActions>
      </form>
    </Dialog>
  );
}
