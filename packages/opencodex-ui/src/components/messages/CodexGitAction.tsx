import CommitOutlinedIcon from "@mui/icons-material/CommitOutlined";
import { Paper, Stack, Typography } from "@mui/material";
import { useTranslation } from "react-i18next";
import type { CodexGitDirectiveKind } from "./codexBlockDirectives";

interface CodexGitActionProps {
  "data-git-kind": CodexGitDirectiveKind;
  "data-git-cwd": string;
  "data-git-branch"?: string;
}

/** Displays the workspace and branch reported by an assistant's Git directive. */
export function CodexGitAction({
  "data-git-kind": kind,
  "data-git-cwd": cwd,
  "data-git-branch": branch
}: CodexGitActionProps) {
  const { t } = useTranslation();
  const branchLabel = branch === undefined ? null : (
    <Typography variant="caption" component="div" color="text.secondary">
      {t("message.gitDirective.branch", { branch })}
    </Typography>
  );

  return (
    <Paper variant="outlined" sx={{ my: 0.75, px: 1.5, py: 0.75 }}>
      <Stack direction="row" spacing={1} sx={{ alignItems: "flex-start" }}>
        <CommitOutlinedIcon fontSize="small" color="action" />
        <Stack sx={{ minWidth: 0, overflowWrap: "anywhere" }}>
          <Typography variant="subtitle2" component="div">{t(`message.gitDirective.${kind}`)}</Typography>
          <Typography variant="caption" component="div" color="text.secondary">{cwd}</Typography>
          {branchLabel}
        </Stack>
      </Stack>
    </Paper>
  );
}
