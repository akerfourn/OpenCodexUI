/**
 * Displays a terminal error reported for a Codex turn.
 */
import ErrorOutlineOutlinedIcon from "@mui/icons-material/ErrorOutlineOutlined";
import BugReportOutlinedIcon from "@mui/icons-material/BugReportOutlined";
import { Box, IconButton, Tooltip, Typography } from "@mui/material";
import { observer } from "mobx-react-lite";
import { useEffect } from "react";
import { useTranslation } from "react-i18next";

import type { ThreadTurnErrorLog } from "../../stores/chat/ChatEventLogStore";

type TurnErrorRowProps = {
  turnId: string;
  message?: string | null;
  errorLog?: ThreadTurnErrorLog;
  showTurnDiagnostic?: boolean;
  onOpenTurnDiagnostic?(): void;
};

/**
 * Renders a compact, high-contrast turn error.
 *
 * @param props Error row properties.
 * @returns Rendered error row.
 */
export function TurnErrorRow({
  turnId,
  message,
  errorLog,
  showTurnDiagnostic = false,
  onOpenTurnDiagnostic
}: TurnErrorRowProps) {
  const { t } = useTranslation();
  useEffect(() => errorLog?.watch(), [errorLog]);

  const messages = collectMessages(message, errorLog?.readMessages(turnId) ?? []);
  const details = messages.length === 0 ? null : (
    <Box component="ul" role="list" sx={{ listStyle: "none", my: 0, pl: 3 }}>
      {messages.map((text) => (
        <Typography
          key={text}
          component="li"
          variant="body2"
          color="text.secondary"
          sx={{ whiteSpace: "pre-wrap", overflowWrap: "anywhere", mt: 0.25 }}
        >
          {text}
        </Typography>
      ))}
    </Box>
  );
  const diagnosticAction = showTurnDiagnostic && onOpenTurnDiagnostic !== undefined ? (
    <Tooltip title={t("turnDiagnostics.title")}>
      <IconButton
        aria-label={t("turnDiagnostics.title")}
        size="small"
        onClick={onOpenTurnDiagnostic}
        sx={{ color: "inherit", ml: 0.5 }}
      >
        <BugReportOutlinedIcon fontSize="small" />
      </IconButton>
    </Tooltip>
  ) : undefined;

  return (
    <Box component="article" sx={{ px: 1.5 }}>
      <Box sx={{ display: "flex", alignItems: "center", gap: 0.5 }}>
        <ErrorOutlineOutlinedIcon fontSize="small" color="error" />
        <Typography variant="caption" color="text.secondary">{t("message.turnFailed")}</Typography>
        {diagnosticAction}
      </Box>
      {details}
    </Box>
  );
}

export const TurnErrorRowX = observer(TurnErrorRow);

/** Deduplicates the journal summaries while preferring the full terminal message. */
function collectMessages(
  errorMessage: string | null | undefined,
  loggedMessages: readonly string[]
): string[] {
  const terminalMessage = errorMessage?.trim() ?? "";
  const terminalKey = terminalMessage.replace(/\s+/g, " ");
  const messages = new Map<string, string>();

  for (const loggedMessage of loggedMessages) {
    const text = loggedMessage.trim();
    const key = text.replace(/\s+/g, " ");
    if (key.length > 0 && !isAbbreviatedMessage(key, terminalKey)) {
      messages.set(key, text);
    }
  }

  if (terminalMessage.length > 0) {
    messages.set(terminalKey, terminalMessage);
  }

  return Array.from(messages.values());
}

/** Recognizes the abbreviated error text produced by either backend's event log. */
function isAbbreviatedMessage(summary: string, fullMessage: string): boolean {
  return summary.endsWith("...") &&
    (summary.length === 240 || Array.from(summary).length === 240) &&
    fullMessage.startsWith(summary.slice(0, -3));
}
