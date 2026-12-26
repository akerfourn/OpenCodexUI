import { useContext } from "react";
import { Paper, Stack, Typography } from "@mui/material";
import { MarkdownLink } from "./MarkdownLink";
import { MarkdownLinkContext } from "./MarkdownLinkContext";

interface CodexReviewCommentProps {
  "data-review-title": string;
  "data-review-body": string;
  "data-review-file": string;
  "data-review-start"?: number;
  "data-review-end"?: number;
}

/** Shows a review finding with navigation through the conversation's file link handler. */
export function CodexReviewComment({
  "data-review-title": title,
  "data-review-body": body,
  "data-review-file": file,
  "data-review-start": start,
  "data-review-end": end
}: CodexReviewCommentProps) {
  const links = useContext(MarkdownLinkContext);
  let label = file;
  let href = file;
  if (start !== undefined) {
    label = `${file}:${start}`;
    href = `${file}#L${start}`;
    if (end !== undefined && end > start) {
      label += `–${end}`;
      href += `-L${end}`;
    }
  }
  const location = links === null ? label : <MarkdownLink href={href} {...links}>{label}</MarkdownLink>;

  return (
    <Paper component="aside" variant="outlined" sx={{ my: 1, px: 1.5, py: 1, overflowWrap: "anywhere" }}>
      <Stack spacing={0.25}>
        <Typography variant="subtitle2" component="div">{title}</Typography>
        <Typography variant="caption" component="div" color="text.secondary">{location}</Typography>
        <Typography variant="body2" component="div" sx={{ whiteSpace: "pre-wrap" }}>{body}</Typography>
      </Stack>
    </Paper>
  );
}
