# OpenCodexUI

OpenCodexUI is a local desktop client for Codex CLI.

OpenCodexUI is an independent community project. It is not affiliated with,
endorsed by, or sponsored by OpenAI or the official
[OpenAI Codex](https://github.com/openai/codex) project.

It runs as an Electron application, uses the local `codex app-server`, and keeps
the UI focused on projects, conversations, Git workflows, local tasks, plugins,
and commit message generation.

OpenCodexUI does not bundle Codex and does not replace Codex authentication.
You must already have Codex CLI installed and configured on your machine.

## Features

- Local Electron desktop application.
- Uses the existing local Codex CLI installation.
- Project and source management.
- Inline HTML visualizations in completed assistant replies.
- [Default Codex permissions](docs/source-permissions.md) per source.
- [Browser permissions](docs/browser-permissions.md) per local source and chat.
- [Codex instance status and controls](docs/source-instances.md) per source.
- [Codex standalone updates](docs/source-updates.md) for local and WSL sources.
- [Codex permissions](docs/thread-permissions.md) for an existing conversation.
- Codex conversation list with local SQLite caching.
- Conversation creation, opening, renaming, and last-message editing.
- [Chats outside projects](docs/discussions.md) in an icon tab beside Home,
  with a fixed source and a private working directory for each conversation.
- Stable per-chat model selection, including the first send and later refreshes.
  The composer separately shows the running turn's requested model; changing the
  selector prepares the next turn without changing a running turn's settings.
- Streaming assistant responses.
- Collapsible reasoning and activity blocks.
- Optional steering while Codex is reasoning.
- Markdown rendering with copy buttons on code blocks and Mermaid diagrams.
- File references with `@`.
- Skill references with `$`.
- Image display support in messages.
- Git panel with changed files, staging, commit, pull, and push.
- Home project rows show a gray Git icon for uncommitted edits and a blue one
  for outgoing commits in the main folder's current branch. Visible rows use
  bounded local checks and a short cache; entering Home or refreshing the list
  checks them again without fetching remote updates. Tooltips include the
  observation time, and failed checks appear separately in amber.
- Guided synchronization with a destination review, fresh commit counts, and a
  per-project rebase or merge preference. Conflicts expose file editing,
  explicit resolution staging, continuation, and abort controls.
- Git remote inventory with explicit addition, fetch URL editing, and confirmed
  removal. Separate push URLs remain visible and are preserved when editing.
- Assisted commit message generation.
- Cross-project workspace inventory on Home, with on-demand checks and dated
  disk measurements. Confirmed workspace switches appear in the chat timeline.
- Project tasks and commands panel, with persistent favorites and collapsible
  command groups. Compact cards reveal side actions on hover or keyboard focus.
  Create, rename, and delete groups directly in the panel, including empty groups.
  Choose a group in the command editor or move a command from its action menu;
  deleting a group keeps its commands. Favorites appear first, followed by
  initially collapsed groups, then ungrouped commands. Grouped favorites remain
  visible in their groups; ungrouped favorites appear only in Favorites. Long
  commands are truncated with their full text available on hover.
- Logs page with details and cleanup actions.
- Experimental plugins page.
- Compact quota usage indicators.
- Light, dark, and system themes.

## Requirements

- Codex CLI 0.148.0 or newer, installed locally and available as `codex`.
- A working Codex authentication for that CLI installation.

For development from source:

- Node.js 20 or newer.
- npm 10 or newer.
- Rust and the platform linker for desktop development and packaging.
  Rustup selects the toolchain pinned in `rust/rust-toolchain.toml`.

## Install From A Release

Download the latest release from:

<https://github.com/akerfourn/OpenCodexUI/releases>

Linux builds currently include:

- `OpenCodexUI-<version>.AppImage`
- `open-codex-ui_<version>_amd64.deb`

Windows builds currently include:

- `OpenCodexUI Setup <version>.exe`
- `OpenCodexUI Portable <version>.exe`

The application stores its own settings and cache in the operating system's
application data directory. It does not store Codex credentials.

Packaged installations can check GitHub Releases from the application settings.
Stable updates are checked automatically after startup, but downloading and
installing always require an explicit action. Alpha, beta, and rc releases are
excluded by default and can be enabled separately. The portable Windows build
does not support automatic installation.

## Adding Projects

On **Projects**, use **+** to open an existing folder, create a blank project,
or clone a Git repository. The separate group button organizes the project list.

For a project already on GitHub or another Git server, choose **Clone a Git
repository**. Enter its HTTPS or SSH address, select the execution source, and
provide the full destination path in that source's filesystem. The destination
must be new or empty, and its parent directory must already exist. Host-visible
sources also offer a folder picker. Git uses the source's configured credentials.

Cloning opens the project only after Git succeeds. A failed import keeps its
inputs and diagnostic visible so you can correct the address, access, or path.

## Inline Visualizations

An assistant can save a self-contained HTML file in the conversation's
workspace and reference it on its own line of Markdown.

```text
visualize{"path":"output/chart.html","title":"Quota history","mode":"wide"}
```

`path` is required. `title` and `mode` are optional. Relative paths start at
the conversation's workspace root, and absolute paths for inline rendering
must stay inside that workspace on its own source. Inline styles, scripts
and data assets run in an isolated frame.
Embed dependencies in the HTML file. Remote assets and ChatGPT host APIs
are unavailable in this renderer.

The setting under **Settings → Message display defaults** is enabled by
default. Disabling it displays a link that opens the HTML file through the
usual file opener. The referenced file must remain available to reopen the
visualization.

## Git Synchronization

On Home, a gray Git indicator marks uncommitted changes in the main project
folder. Files and directories deferred in OpenCodexUI are excluded from this
indicator; staged changes still count. Deferring or restoring a path updates
the cached indicator without another Git scan. Outgoing commits keep their blue
indicator regardless of deferred files.

Use **Synchronize and push** in the Git panel to fetch and review the selected
remote and branch before sending commits. The review shows fresh local/remote
commit counts and offers rebase or merge when histories have diverged. Its
strategy can be saved as the project's default. Tracking is configured only
when the corresponding option is selected.

If integration pauses, open the listed files, resolve their contents and mark
each resolution before continuing. Git's own worktree metadata preserves this
state across application restarts; reopen the synchronization dialog to recover
it. Continuing finishes the Git operation and requires a fresh destination
review before pushing. Abort returns to the pre-integration state after an
explicit confirmation. Detailed Git diagnostics remain available separately.

The workflow keeps untracked/ignored files, refuses colliding paths and tracked
uncommitted edits, and never force-pushes or automatically stashes changes.
Rebase is refused when commits are already known on another remote. Mirroring
and multiple push endpoints require the ordinary Git workflow; custom tracking
rules are preserved unless standard tracking setup is explicitly supported.

## Development Setup

Install dependencies:

```bash
npm install
```

Start the Electron app in development mode:

```bash
npm run dev
```

The dev script starts the Vite renderer, rebuilds the monorepo packages used
by the app, and restarts Electron when backend or main-process code changes.
Development launches build the local Rust daemon when the selected backend
uses it.

UI changes are picked up by Vite without manually restarting the app.

The desktop uses Node.js by default. Select **Rust (experimental)** in
Settings to try the standalone daemon. Electron saves the choice in
`experimental.json` in the profile and applies it on the next launch.
`OPENCODEX_BACKEND` takes precedence over the saved selection. To try Rust
for one development session, set it before launching the app.

```powershell
$env:OPENCODEX_BACKEND = "rust"
npm run dev
```

Clear `OPENCODEX_BACKEND` to return to the saved selection. The `legacy`
override selects the stable Node.js backend. The `daemon` override runs the
compatibility worker behind the Rust launcher for comparison. The desktop modes
use the same profile files and SQLite database. An invalid override stops
startup with an error. The `rust` mode starts without a compatibility worker
and reports unsupported application requests by name.

The standalone daemon owns profile settings, SQLite, the project and source
catalogues, workspace orchestration, and Codex sessions. Electron launches it,
forwards application requests over private stdio pipes, and handles native UI
effects such as file dialogs and desktop notifications. Rusqlite includes its
own SQLite library in the package.

Rust opens fresh profiles and upgrades every historical SQLite schema,
including profiles still using the legacy cache directory. Import takes a
consistent snapshot of committed data, including the WAL, and retains the
original cache. Rust also initializes local worktree storage on the first
desktop startup and supports editing storage locations by source.

This mode supports opening and registering local projects, discovering
existing Git worktrees and creating or recovering a checkout. Worktree
creation requires a trusted primary checkout in Codex. Ordinary worktree
conversations use an isolated profile that Codex must load and confirm.
The daemon can synchronize context folders in project and worktree profiles
while preserving the surrounding TOML. Trust confirmations identify the
owning source and verify the resulting Codex configuration. Local
conversations support paginated history, streaming, approvals, renaming,
archiving, deletion, last-message editing, and file attachments. Rust also
manages Codex goals, inline reviews, and compaction, and reads sub-agent
hierarchies and their readonly transcripts. Project goals and individual
message rendering overrides use the same SQLite records in both backends.
Both backends read the same stored turns and attachments.
Personal discussions have their own source-owned directory and stay outside
the project catalogue. An interrupted creation can recover the same Codex
conversation before sending the draft's first message.
Conversation and worktree changes use the shared SQLite operation journals.
Local workspaces support locking, reattachment after a manual
move, activity and change checks, disk usage, and running an existing
preparation command. The daemon can move the principal directory, repair
its Git links, and resume the same chats after verifying their policies.
Managed secondary worktrees support immediate and scheduled removal. A
queued removal waits for a running, idle source and checks terminals,
managed commands, and Docker Compose before dispatch. Recovery uses the
shared journals and verifies observed state before publishing changes.

WSL distributions on Windows and POSIX SSH hosts can run the same chat
flows through their own Codex app-server. SSH uses the host's OpenSSH client
and its configured keys, agent and host verification in batch mode. Add the
source under Sources, select it under Projects, and enter an absolute path on
that source. The daemon can also discover projects from Codex history, find
existing worktrees, switch conversations between verified workspaces, run an
existing preparation command, and read Git status, tags and Compose inventory
from the source. File attachments are transferred to the source's Codex home.
Custom commands use host paths when local access is enabled, including for
worktree locking, moves, reattachment and removal. Custom sources
without local access use the connected filesystem. Project paths can use POSIX
syntax, Windows drive letters or UNC shares. The Rust backend supports file
operations and worktree creation, moves and removals on Windows custom sources
as well as on POSIX sources.
Codex version checks run through the same command and transport as the
selected source.
The daemon caches Codex release metadata and uses the installed standalone
CLI's updater for eligible local and WSL installations. It pauses only the
selected source, checks its installed version, and resumes an instance that
was running before the update.

Local sources support optional process priority and CPU limits. On Windows,
the relay and its descendants join a Job Object before Codex starts. Linux
CPU quotas require a working user systemd manager with cgroup v2. The daemon
checks host support before accepting a new policy. Changing a policy restarts
the idle source and keeps its projects and conversations attached.

Rust manages project visibility, display names, preferences and token
statistics. It can clone a project on its selected source and run saved project
commands with live output, cancellation and optional logs. Command definitions,
groups and rules use the shared SQLite tables. Local rule files keep their
external-change confirmation, policy check and Codex restart controls.
The Home Docker panel manages containers in the host CLI context. The Compose
panel runs service actions and reads logs on the selected source. Secondary
worktrees keep their own stable Compose project names.

The Rust Git panel can initialize a repository, stage and unstage files,
compare the index and working tree, and commit using the project's saved branch
protection. It also reads commit history and details, creates and switches
branches, manages remote configuration and tags, and performs branch
exchanges. Guided synchronization reviews both commit identities before
integration. Git records conflicts in the worktree so they can be resolved
or aborted after a restart. Commit message generation uses staged metadata
and an ephemeral Codex thread on the selected source.

The daemon reads source permissions from Codex. It checks managed
requirements and the current configuration version before saving user
defaults through the selected source. Conversation permission edits follow
the owning source and preserve custom access profiles. Local browser rule
edits preserve unrelated TOML and save the previous version before replacing
it. Codex reload waits for an idle source.

The local Files panel can browse folders, edit working tree files and save
with revision checks. Saves preserve UTF-8 BOMs and line endings. Copy, rename
and removal operate on the selected worktree. External links use the saved
workspace grants. The backend reads image, PDF and audio previews, and
provides composer file and skill search on the selected source. WSL, SSH and
supported custom sources run the same file operations in their own filesystem
using the Rust file helper. This also supplies the working copy for remote Git
diffs. The daemon serves live HTML previews over loopback and checks workspace
permissions when loading their relative resources.

Release packages include the helper for Linux, macOS and Windows on x64 and arm64.
The daemon transfers the matching executable through the connected Codex
source and verifies its checksum before running it. For development, build
and stage the helper with the Rust target for the source platform. For
example, use `npm run build:source-files -w apps/electron-app -- linux-x64`
for a Linux x64 source. `npm run dev` stages the files from
`apps/electron-app/build/source-files` beside the daemon.

Remote worktree creation runs Git on the selected source. Git's worktree
administration directory retains a receipt after successful creation.
Recovery checks that receipt and verifies the exact checkout before updating
the SQLite catalogue if the connection drops before acknowledgement.

Rust moves secondary remote worktrees through Git on the selected source.
Recovery verifies the original Git administration directory, commit and
branch at the destination before publishing the new path for existing chats.
The next turn verifies the worktree's permission profile at that path.
Rust also manages Git locks on the source and can reattach a manually moved
directory once Git recognizes it at the new location.

Remote worktree removal supports immediate and deferred execution. Scheduling
uses the source to inspect the checkout. The queue waits for a connected,
idle source, and Git records a receipt after removing the worktree. Recovery
checks that receipt if acknowledgement was lost.

Moving a remote primary checkout uses the Rust file helper for a
same-filesystem rename. The daemon verifies the original directory identity,
repairs Git links on the source, and publishes the new paths and conversation
rebinds together. Recovery also accepts primary moves journaled by the
compatibility backend.

Disk usage and change checks run in the selected source's filesystem. The
Rust helper measures files and Git status supplies the change inventory.
Complete observations update the shared SQLite baseline. Partial observations
keep the last complete result.

### Standalone application daemon

Run `opencodex-daemon --app-stdio` with no further arguments to open an
application connection using Rust alone. The connection uses one JSON frame per
line on stdin and stdout. The first request selects an absolute profile
directory and returns the effective settings.

```json
{"kind":"request","id":1,"method":"open","params":{"protocolVersion":1,"userDataPath":"/path/to/profile"}}
```

In this mode, `request` handles `app.bootstrap`, cached `projects.list` and
`sources.list`, settings and emoji preferences, project tasks, and project
groups. Rust initializes new profiles and upgrades every version of the SQLite
cache, starting at schema 1. Upgrades reserve the SQLite writer until the
migration ledger is committed. A cache in the old directory is imported from
a consistent SQLite snapshot that includes committed WAL data.

The standalone backend handles application log policies, per-source quota and
token history, and rate-limit reset credits. Conversation journals retain
metadata in memory. Developers can inspect a turn's request, acknowledgement,
and output digest through the same diagnostic view used by the Node backend.
The plugins page reads, searches, refreshes, installs, and uninstalls through
the selected Codex source. The daemon keeps browse pages in memory and clears
the source's catalog after an acknowledged installation change.

Use `codex.session.open` with a `sourceId` to start a local, WSL or POSIX SSH
Codex source from the profile. Passing `null` selects the configured default
source. The response includes the selected ID and an `openRequestId`. Wait
for the corresponding
ready reply in a `codex.frame` notice, then send JSON-RPC frames with
`codex.session.send` using `{ sourceId, frame }`. Engine results, streaming
events, and approval requests arrive as `codex.frame` notices on that source.
`codex.session.close` takes the same `sourceId`, and closing stdin shuts down
the application and its sessions.

Use `npm run generate:cache-schema` with the Node SQLite binding after changing
the migrations. The cache suites compare the fresh schema with the result of
replaying the historical migrations in both backends.

### Codex source transport

In desktop mode the Rust daemon owns each local Codex relay process. The
worker prepares the launch policy and uses virtual pipes for its RPC client.
Start, stop, and restart wait for the corresponding daemon operations.
The worker opens each local Codex session with an
`opencodex/session/open` JSON-RPC request on stdin. It supplies
`protocolVersion: 1`, `clientInfo` and `experimentalApi`. The daemon
initializes Codex and replies with `status: "ready"` and the source's
`codexHome` (or `null` when Codex omits it). Startup failures are returned
as correlated errors. Catalog refreshes use `opencodex/threads/list` on the
same pipes. The daemon translates the filters and returns source thread
summaries with opaque cursors. Thread and turn controls use
`opencodex/thread/*` and `opencodex/turn/*` on the same session, with
`workingDirectory` for source paths. The daemon sends chat notifications
as `opencodex/chat/event` and offers `opencodex/approvals/requested` with
a session-local handle. The client replies with `{ opencodexDecision }`,
and the daemon applies the decision to the originating request.

Source operations for files, process I/O, configuration, skills, plugins,
account metadata and realtime dictation also use the daemon's local request
prefix. Process commands carry an argv array and source working directory.
The daemon normalizes model pages, indexed file matches and enabled skills. It
checks the effective workspace policy using a live configuration read.

By default, opening the app does not create a project from the process working
directory. To force an initial project for development:

```bash
OPENCODEX_PROJECT_PATH=/path/to/project npm run dev
```

## Build And Validate

Run type checking:

```bash
npm run typecheck
```

Run tests:

```bash
npm test
```

From the `rust/` directory, `cargo test --workspace --locked` runs the
application and Codex transport tests with synthetic messages and processes
launched with Node.js. Both Codex transport suites replay the fixture at
`tests/fixtures/codex-rpc/parallel-exchange.jsonl`.

Composer hook tests opt into a `jsdom` environment to exercise React effects,
keyboard handling and Lexical insertion with controlled source responses.
This development dependency stays on 26.x to support the project's Node.js
20 minimum without raising its minor-version requirement.

Build the app without packaging:

```bash
npm run build
```

Build distributable packages:

```bash
npm run dist
```

Build an unpacked local distribution:

```bash
npm run dist:dir
```

The desktop package embeds the Rust daemon for its target OS and architecture.
Run the packaged application with `--check-rust-daemon` to verify startup,
SQLite, the packaged commit prompt, and shutdown for Node.js and the
compatibility mode. The `--check-rust-daemon-standalone` check saves the Rust
opt-in and verifies standalone startup. Both checks use temporary profiles
and run without opening a window.

`npm test` rebuilds `better-sqlite3` for Node.js.
`npm run dev` rebuilds it for Electron.

## Generate Icons

Application icons are generated from the reference icon asset:

```bash
npm run icons
```

Generated icons are written under `apps/electron-app/build`.

## Generate Codex App-Server Types

Generated Codex app-server types live in
`packages/codex-rpc/src/generated`.

Regenerate them with:

```bash
npm run generate:codex-types
```

This command requires a Codex CLI version that supports app-server type
generation.

## Project Structure

```txt
apps/electron-app
  Desktop shell, preload, renderer bootstrap, compatibility worker bundle

rust/daemon
  Application and local Codex protocols, worker lifecycle, profile settings

packages/codex-rpc
  JSONL stdio client for codex app-server

packages/opencodex-protocol
  UI/backend protocol shared by the renderer and backend

packages/opencodex-cache
  SQLite persistence, migrations, and cache normalization

packages/opencodex-core
  Backend orchestration, sources, cache, and Codex mapping

packages/opencodex-ui
  React components, MobX stores, Markdown rendering, UI state
```

Important boundaries:

- `codex-rpc` does not depend on Electron.
- `opencodex-protocol` does not depend on Electron, React, or Codex internals.
- `opencodex-core` does not depend on React.
- `opencodex-ui` does not import Electron directly.
- `apps/electron-app` provides the Electron transport and native integration.

The streaming and renderer performance invariants are documented in
[docs/performance.md](docs/performance.md).

Workspace ownership, execution guards and recovery contracts are documented in
[docs/workspaces.md](docs/workspaces.md).

## Local Data

OpenCodexUI stores local application data in Electron's `userData` directory.

This includes:

- `settings.json`
- the SQLite cache database
- optional local command logs

The settings file is merged with application defaults. Current defaults include:

```json
{
  "codexCommand": "codex",
  "defaultSourceId": null,
  "defaultModel": null,
  "defaultReasoningEffort": "medium",
  "commitMessageModel": null,
  "commitMessageReasoningEffort": "medium",
  "commitMessageLanguage": "en",
  "showActivityPanel": true,
  "experimentalApi": true,
  "allowTurnSteering": false,
  "language": "system",
  "colorScheme": "system",
  "enterKeyBehavior": "newline",
  "versioningVocabulary": "simple",
  "allowPrereleaseUpdates": false
}
```

## Notes And Limitations

- The plugins page is experimental and depends on Codex CLI support.
- Some historical Codex activity details may not be available from the CLI API.
- Local command execution is intended for user-defined project tasks; review
  commands before running them.
- Windows workspace commands use PowerShell 7 (`pwsh.exe`) when available on
  the source's `PATH`, falling back to Windows PowerShell (`powershell.exe`).
  Linux, macOS and WSL workspaces use `sh -lc`. Shell selection runs on the
  workspace's source before starting the task; failures never retry the task
  with another shell. PowerShell profiles are not loaded and the system's
  script execution policy is respected. If that policy blocks an npm `.ps1`
  shim, use `npm.cmd`. Existing CMD-specific commands need to be adapted or
  wrapped explicitly, for example `cmd.exe /d /s /c 'echo %USERPROFILE%'`.
  This affects the Commands module, not the shell selected by the Codex agent.
- Cross-platform support covers Linux and Windows, with macOS intended as a
  supported target once packaging is tested there.
- The renderer bundle is still a single large bundle, so Vite may report a
  chunk-size warning during production builds.
