import { Box, Paper, Typography } from "@mui/material";
import { Children, isValidElement, type ReactElement, type ReactNode } from "react";
import { useTranslation } from "react-i18next";

import type { CodexGitActionProps } from "./CodexGitAction";

interface CodexGitActionsProps {
  "data-git-cwd": string;
  children?: ReactNode;
}

/** Keeps branches and pull requests visible while collapsing routine operations. */
export function CodexGitActions({ "data-git-cwd": cwd, children }: CodexGitActionsProps) {
  const { t } = useTranslation();
  const visible: ReactElement[] = [];
  const routine: ReactElement[] = [];
  for (const child of Children.toArray(children)) {
    if (!isValidElement<CodexGitActionProps>(child)) continue;
    const kind = child.props["data-git-kind"];
    if (kind === "git-create-branch" || kind === "git-create-pr") {
      visible.push(child);
    } else {
      routine.push(child);
    }
  }
  if (visible.length === 0) {
    const latest = routine.pop();
    if (latest !== undefined) visible.push(latest);
  }

  let otherOperations = null;
  if (routine.length > 0) {
    otherOperations = (
      <Box component="details">
        <Typography component="summary" variant="caption" color="text.secondary"
          sx={{ px: 1.5, py: 0.75, cursor: "pointer" }}>
          {t("message.gitDirective.otherOperations")}
        </Typography>
        {routine}
      </Box>
    );
  }

  return (
    <Paper component="section" aria-label={t("message.gitDirective.operations")} variant="outlined"
      sx={{ my: 0.75, overflowWrap: "anywhere", "& > * + *": { borderTop: 1, borderColor: "divider" } }}>
      {visible}
      {otherOperations}
      <Typography variant="caption" component="div" color="text.secondary" sx={{ px: 1.5, py: 0.5 }}>
        {cwd}
      </Typography>
    </Paper>
  );
}
