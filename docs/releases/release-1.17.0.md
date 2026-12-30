# OpenCodexUI 1.17.0

OpenCodexUI 1.17.0 adds personal discussions outside projects, inline HTML
visualizations in chat, and steady-pace markers for Codex quotas. It also
introduces a standalone Rust backend as an experimental desktop option.

## Requirements and upgrading

Use **Codex CLI 0.148.0 or newer** on each source. OpenCodexUI uses the Codex
installation and authentication configured for that source.

The desktop defaults to **Node.js**. To try the standalone backend, select
**Rust (experimental)** under **Settings → Application backend** and restart
OpenCodexUI. Both backends use the same local profile and SQLite cache.

## Personal discussions

- Use the **Discussions** tab beside Home for conversations outside a project.
  Choose the Codex source for new conversations from the sidebar.
- Sending the first message creates the Codex conversation and a dedicated
  working directory under the selected source's Codex home. Each conversation
  retains its own source.
- Use the regular composer, attachments, file explorer, previews, and
  conversation permissions in a discussion. Generated files open in the
  existing document tabs.
- Search, rename, archive, and restore discussions independently of the
  project list. Notifications route to the relevant discussion, and cached
  history remains readable if its source is removed.
- Verify interrupted setup from the sidebar before retrying a first message.
  Recovery checks the working directory and source before reusing a Codex
  conversation. Deleting a discussion retains the files in its directory.

## Codex output and chat navigation

- Display referenced HTML files inline in completed assistant replies.
  OpenCodexUI resolves both workspace visualization files and files in the
  conversation's Codex visualization directory on the owning source.
- Inline HTML previews are enabled by default and run in an isolated frame.
  Turn them off under **Settings → Message display defaults** to display file
  links that use the regular opener.
- Show Codex review comments as cards linked to the file and line range.
  Group related Git operations together, with branch and pull request details
  visible and staging, commit, and push details available on expansion.
- Keep the first prompt visible while conversation history loads. Reconcile
  older duplicate steering entries while keeping distinct sends of identical
  text visible.
- Return to a conversation from a file preview while its history is loading.
  The file stays open in its document tab.

## Quota pacing

The five-hour and weekly quota bars show how much quota would remain at a
steady pace until the next reset. The thin marker updates each minute. A bar
that falls short of the marker indicates faster-than-steady use. A bar that
extends past it indicates more quota remaining than expected at that point.

## Experimental Rust backend

- Run the application service and Codex sessions in a standalone daemon.
  Electron handles the desktop window, native file dialogs, and notifications.
- Manage sources, projects, and worktrees from the daemon. Open local, WSL,
  SSH, and supported custom sources with their own filesystem paths and
  permissions.
- Use streaming chat, approvals, paginated history, last-message editing,
  attachments, goals, inline reviews, and sub-agent transcripts in Rust mode.
- Use the Git panel for status, diffs, history, staging, commits, branches,
  remotes, and guided synchronization. Project commands and Compose operations
  execute in the selected source context.
- Create, move, lock, reattach, and remove supported remote Git worktrees.
  Recovery checks the source checkout and operation records before updating
  the stored paths and conversation associations.
- Browse and edit files on the source with revision checks and workspace file
  permissions. On packaged installations, the daemon transfers and verifies
  the matching Rust file helper automatically. The Linux and Windows
  installers include helpers for Linux, macOS, and Windows on x64 and ARM64.
- Use the existing dictation models with the native Rust worker and keep
  debugger configurations in the shared SQLite profile. The debugger uses
  the bundled JavaScript adapter.

## Git, workspace, and terminal fixes

- Generate a commit message using the current staged selection while keeping
  other working-tree changes outside the index.
- Preserve project trust settings during workspace creation, moves, and
  preparation. Keep native source paths in permission setup and diagnostics,
  including Windows paths, and identify mismatched permission fields.
- Open a terminal in the selected project directory using the terminal's
  native working-directory option. Linux launchers resolve supported terminal
  aliases, and Windows Terminal opens a new window for the project.

## Profile data

SQLite migrations 56 and 57 record discussion environments and guard against
concurrent creation of the same discussion. Existing project and conversation
associations are preserved. The Rust backend can upgrade older caches and
import a legacy cache from a consistent SQLite snapshot.

[Full diff](https://github.com/akerfourn/OpenCodexUI/compare/v1.16.0...v1.17.0)
