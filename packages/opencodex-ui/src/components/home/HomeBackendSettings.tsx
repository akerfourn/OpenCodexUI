import { MenuItem, TextField } from "@mui/material";
import { useEffect, useState } from "react";
import type { ChangeEvent } from "react";
import { useTranslation } from "react-i18next";
import { isBackendMode } from "@open-codex-ui/opencodex-protocol";
import type { OpenCodexBackendPreferences } from "@open-codex-ui/opencodex-protocol";
import type { RootStore } from "../../stores/RootStore";

const backendLabels = {
  daemon: "settings.backendDaemon",
  legacy: "settings.backendNode",
  rust: "settings.backendRust"
} as const;

/** Selects the desktop backend for the next application launch. */
export function HomeBackendSettings({ store }: { store: RootStore }) {
  const { t } = useTranslation();
  const [preferences, setPreferences] = useState<OpenCodexBackendPreferences | null>(null);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    let active = true;
    void store.request<OpenCodexBackendPreferences>({ type: "app.backendPreferences.get" }).then(
      value => { if (active) setPreferences(value); },
      () => undefined
    );
    return () => { active = false; };
  }, [store]);

  /** Applies a saved choice only after Electron confirms persistence. */
  async function handleChange(event: ChangeEvent<HTMLInputElement>): Promise<void> {
    const backend = event.target.value;
    if (!isBackendMode(backend) || saving) return;
    setSaving(true);
    try {
      setPreferences(await store.request<OpenCodexBackendPreferences>({ type: "app.backendPreferences.set", backend }));
    } catch {
      // The shared request boundary reports the failure.
    } finally {
      setSaving(false);
    }
  }

  if (preferences === null) return null;
  const activeBackend = t(backendLabels[preferences.runningBackend]);
  const hint = preferences.environmentOverride === null
    ? t("settings.backendRestart", { backend: activeBackend })
    : t("settings.backendEnvironmentOverride", { backend: activeBackend });
  const savedCompatibilityOption = preferences.backend === "daemon"
    ? <MenuItem value="daemon">{t(backendLabels.daemon)}</MenuItem>
    : null;

  return (
    <TextField
      select
      fullWidth
      size="small"
      label={t("settings.backendLabel")}
      value={preferences.backend}
      disabled={saving}
      helperText={hint}
      onChange={handleChange}
    >
      <MenuItem value="legacy">{t(backendLabels.legacy)}</MenuItem>
      <MenuItem value="rust">{t(backendLabels.rust)}</MenuItem>
      {savedCompatibilityOption}
    </TextField>
  );
}
