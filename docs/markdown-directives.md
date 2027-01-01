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
  `[path="..." purpose="output"}` variant. Local paths display their filename.
  HTTP(S) citations display their URL and open through the chat link handler.

Inline attributes must be quoted. The `purpose` attribute is metadata and link
opening follows the usual chat rules. OpenCodexUI rejoins citations split by
Markdown's automatic URL detection. [Codex TUI citation tests](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/tui/src/markdown_render/file_citations_tests.rs#L18-L55)

## Standalone blocks

A completed assistant reply can contain a review comment or one or more Git
operations on their own line.

```text
::code-comment{title="Race" body="Keep edits." file="editor.ts" start=42 end=44}
::git-stage{cwd="/workspace/project"}
::git-commit{cwd="/workspace/project"}
::git-create-branch{cwd="/workspace/project" branch="fix/draft"}
::git-push{cwd="/workspace/project" branch="fix/draft"}
::git-create-pr{cwd="/workspace/project" branch="fix/draft" isDraft=true}
```

Review cards show the title, explanation and linked file range. Line numbers
are optional. Both spaces and commas can separate attributes. Adjacent Git
operations with the same `cwd` share a card. Branch creation and pull requests
stay visible, and staging, commits and pushes are available in its expandable
details. A pull request's optional HTTP(S) `url` opens as a normal chat link.
`isDraft=true` displays the draft state.

[Review example](https://github.com/openai/codex/issues/23092) ·
[Codex Git parser](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/tui/src/git_action_directives.rs#L183-L205)

## HTML visualizations

`::codex-inline-vis{file="chart.html"}` identifies an HTML file in the
conversation's Codex visualization directory. OpenCodexUI resolves the file on
the conversation's source. Both this form and the `visualize` content reference
use the chat visualization setting. The enabled setting displays the preview
inline. The disabled setting displays a file link.

[Codex visualization parser](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/tui/src/inline_visualization.rs#L367-L382)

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
