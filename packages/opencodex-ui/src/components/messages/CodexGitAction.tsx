import OpenInNewOutlinedIcon from "@mui/icons-material/OpenInNewOutlined";
import { Box, Stack, Typography } from "@mui/material";
import { useContext } from "react";
import { useTranslation } from "react-i18next";

import type { CodexGitDirectiveKind } from "./codexBlockDirectives";
import { MarkdownLink } from "./MarkdownLink";
import { MarkdownLinkContext } from "./MarkdownLinkContext";

export interface CodexGitActionProps {
  "data-git-kind": CodexGitDirectiveKind;
  "data-git-branch"?: string;
  "data-git-url"?: string;
  "data-git-is-draft"?: "true";
}

/** Displays one reported Git operation and its optional web link. */
export function CodexGitAction({
  "data-git-kind": kind,
  "data-git-branch": branch,
  "data-git-url": url,
  "data-git-is-draft": isDraft
}: CodexGitActionProps) {
  const { t } = useTranslation();
  const links = useContext(MarkdownLinkContext);
  const number = pullRequestNumber(url);
  const label = number === undefined
    ? t(`message.gitDirective.${kind}`)
    : t("message.gitDirective.pullRequest", { number });
  let action = <Typography variant="body2" component="span">{label}</Typography>;
  if (url !== undefined && links !== null) {
    action = (
      <Typography variant="body2" component="span" sx={{ fontWeight: 600 }}>
        <MarkdownLink href={url} {...links}>
          {label} <OpenInNewOutlinedIcon sx={{ fontSize: "0.9em", verticalAlign: "baseline" }} />
        </MarkdownLink>
      </Typography>
    );
  }

  let metadata = null;
  if (kind === "git-create-pr" && isDraft === "true") {
    metadata = (
      <Typography variant="caption" component="span" color="text.secondary"
        sx={{ px: 0.75, border: 1, borderColor: "divider", borderRadius: 0.75 }}>
        {t("message.gitDirective.draft")}
      </Typography>
    );
  } else if (branch !== undefined && kind !== "git-create-pr") {
    metadata = (
      <Box component="code" sx={{ color: "text.secondary", fontSize: "0.8em" }}>{branch}</Box>
    );
  }

  return (
    <Stack direction="row" sx={{ flexWrap: "wrap", alignItems: "baseline", gap: 1, px: 1.5, py: 0.75 }}>
      {action}
      {metadata}
    </Stack>
  );
}

/** Uses the numeric identifier when the source provides a recognizable pull request URL. */
function pullRequestNumber(url: string | undefined): string | undefined {
  if (url === undefined) return undefined;
  return /\/(?:pull|pull-requests|pullrequest|merge_requests)\/(\d+)\/?$/u.exec(new URL(url).pathname)?.[1];
}
