# Codex presentation directives

Some assistant replies contain presentation hints inside `agentMessage.text`.
The [app-server documentation](https://learn.chatgpt.com/docs/app-server)
describes the text transport. The forms below are compatibility rules based on
observed messages.

## Supported hints

- `:codex-followup[Label]{prompt="Suggested next message"}` renders a button.
  Clicking queues text for the current chat's rich-text composer. It appends to
  existing content, preserves references and attachments, and never sends a turn.
  Suggestions are disabled while submission is awaiting acknowledgement.
- `:codex-file-citation[Label]{path="/project/report.xlsx" purpose="output"}`
  renders a file link through the existing source/workspace-aware link handler.
  Existing modifier-click and file-opening preferences still apply.
- Unlabelled citations accept `{path="..."}` and the observed attribute-only
  `[path="..." purpose="output"}` variant. The filename becomes the label.

Inline attributes must be quoted. File links accept filesystem paths. The
`purpose` attribute is metadata and file opening follows the usual chat rules.

## Standalone blocks

A completed assistant reply can contain a review comment or a Git operation on
its own line.

```text
::code-comment{title="Race" body="Keep edits." file="editor.ts" start=42 end=44}
::git-stage{cwd="/workspace/project"}
::git-commit{cwd="/workspace/project"}
::git-push{cwd="/workspace/project" branch="fix/draft"}
```

Review cards show the title, explanation and linked file range. Line numbers
are optional. Both spaces and commas can separate attributes. Git cards show
the operation reported in the message, its directory and any supplied branch.
Render-time behavior is limited to display and normal file-link navigation.

[Review example](https://github.com/openai/codex/issues/23092) ·
[Git examples](https://github.com/openai/codex/issues/30344)

## Rendering boundaries

`remarkCodexDirectives` transforms complete inline hints within Markdown text.
`remarkAssistantBlocks` recognizes complete standalone blocks before parsing
their payloads as Markdown. Code examples and unknown or incomplete directives
retain their normal Markdown rendering.

The transform creates escaped text and controlled React elements; it does not
parse raw HTML or evaluate attributes. Rendering caches only immutable trees.
Contexts resolve file actions and the current composer when those trees mount,
preventing cached suggestions from retaining another chat's draft target.

The original message remains unchanged for persistence, copying and plain-text
views. Tests cover observed forms, quoted values, Windows paths, code examples,
unsafe schemes, cached submitting state and composer suggestion queuing.
