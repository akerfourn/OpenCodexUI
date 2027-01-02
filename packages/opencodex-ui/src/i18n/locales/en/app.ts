/**
 * English translations for the application UI domain.
 */
import type { TranslationShape } from "../../translationShape.js";
import type { frApp } from "../fr/app.js";

export const enApp = {
  approval: {
    accept: "Accept",
    acceptForSession: "Accept for session",
    acceptWithExecpolicyAmendment: "Accept and allow {{command}}",
    applyNetworkPolicyAllow: "Allow {{host}}",
    applyNetworkPolicyDeny: "Block {{host}}",
    availableActions: "Available choices",
    cancel: "Cancel",
    command: "Command",
    commandDescription: "Codex wants to run this command.",
    copyRaw: "Copy technical details",
    cwd: "Working directory",
    decline: "Decline",
    fileChange: "File changes",
    fileChangeDescription: "Codex is asking to modify files within this scope.",
    grantRoot: "Allowed scope",
    other: "Codex request",
    otherDescription: "Codex is asking for approval to continue.",
    permissions: "Permissions",
    permissionsDescription: "Codex is asking for additional permissions to continue.",
    rawDetails: "Technical details",
    reason: "Reason",
    required: "Approval required"
  },
  header: {
    contextUsageTooltip:
      "Current context: {{used}} / {{max}} tokens used ({{percent}}%). Thread total: {{total}} tokens.",
    model: "Model: {{model}}",
    openProject: "Open project",
    reasoning: "Reasoning: {{effort}}",
    refresh: "Refresh",
    rename: "Rename"
  },
  onboarding: {
    codexDescription: "OpenCodexUI drives your local Codex installation. The app does not bundle Codex and does not use separate authentication.",
    codexDocs: "Codex documentation",
    codexMissing: "Codex is not detected for the default source.",
    codexOutdated: "This version is too old. You can force usage, but some actions may fail.",
    codexOutdatedStatus: "Codex is detected in version {{version}}, but this version is too old.",
    codexReady: "Codex is ready in version {{version}}.",
    codexTitle: "Codex CLI",
    finish: "Start",
    forceOutdatedCodex: "Force usage of this version",
    gitDescription: "Git lets OpenCodexUI track changes, prepare saves, and work with branches from the app.",
    gitMissing: "Git is not detected on this machine.",
    gitOptional: "Git is recommended for versioned projects, but you can continue without it.",
    gitReady: "Git is ready in version {{version}}.",
    gitTitle: "Git",
    refresh: "Check again",
    subtitle: "Check local prerequisites before you start working with Codex.",
    title: "Welcome to OpenCodexUI",
    unknownVersion: "unknown"
  },
  language: {
    en: "English",
    fr: "Français",
    label: "Language",
    system: "System"
  },
  remoteAccess: {
    title: "Remote access",
    relayUrl: "Relay address",
    deviceName: "Device name",
    pair: "Get a code",
    enterCode: "Enter this code on the relay site to pair the device.",
    waiting: "Waiting for approval on the relay site",
    relayUnavailable: "The relay is unreachable.",
    openRelay: "Open the relay site",
    cancel: "Cancel",
    approved: "Account {{account}} approved this pairing.",
    activate: "Enable connection",
    autoConnect: "Connect when OpenCodexUI starts",
    binding: "Account {{account}} on {{relay}}",
    connect: "Connect",
    disconnect: "Disconnect for this session",
    sharingMode: "Project sharing mode",
    shareSelected: "Only approved projects",
    shareAllExceptExcluded: "All projects except excluded ones",
    manageProjectSharing: "Use Project options in each project's … menu to manage sharing.",
    newProjectsShared: "New projects are shared automatically in this mode.",
    shareCommandDetails: "Share command details",
    shareCommandDetailsHint: "In shared chats, the paired account can read the command, its working directory, and its output, which may contain sensitive data.",
    shareProject: "Share this project remotely",
    excludeProject: "Exclude this project from remote sharing",
    pairToShare: "Pair this device with the relay in Remote access settings to share this project.",
    closeOptions: "Close",
    unpair: "Revoke pairing",
    unpairConfirm: "The device will be removed from the account and disconnected from the relay.",
    connection: {
      disconnected: "Disconnected",
      connecting: "Connecting…",
      online: "Online",
      reconnecting: "Reconnecting…",
      revoked: "Access revoked by the relay",
      replaced: "Connection replaced by another instance"
    }
  },
  settings: {
    backendLabel: "Application backend",
    backendDaemon: "Daemon with compatibility",
    backendNode: "Node.js (default)",
    backendRust: "Rust (experimental)",
    backendRestart: "Running: {{backend}}. Your selection takes effect the next time you launch the app.",
    backendEnvironmentOverride: "Running: {{backend}}. OPENCODEX_BACKEND overrides your saved selection.",
    advancedPerformanceMonitoring: "Advanced performance monitoring",
    advancedPerformanceMonitoringDescription: "Adds per-event-type details to automatic diagnostics. Available only in developer mode.",
    allowOutdatedCodex: "Allow outdated Codex versions",
    allowOutdatedCodexDescription: "Allows using a Codex source that is detected but older than the minimum supported version.",
    allowOutdatedCodexWarning: "This mode may produce errors during Codex actions if the local API does not provide expected features.",
    allowTurnSteering: "Allow steering while thinking",
    allowTurnSteeringDescription: "Allows sending a message into the active turn while Codex is thinking.",
    appUpdates: "Application updates",
    appUpdatesAvailable: "Version {{version}} is available. Download it when you are ready.",
    appUpdatesCheck: "Check for updates",
    appUpdatesChecking: "Checking…",
    appUpdatesCurrentVersion: "Current version: {{version}}",
    appUpdatesDescription: "Stable versions are checked automatically. Downloading and installing remain manual.",
    appUpdatesDownload: "Download",
    appUpdatesDownloaded: "Version {{version}} has been downloaded and is ready to install.",
    appUpdatesError: "The update failed: {{message}}",
    appUpdatesIncludePrerelease: "Include prerelease versions",
    appUpdatesIncludePrereleaseDescription: "Also checks alpha, beta, and rc versions. Disabled by default.",
    appUpdatesInstall: "Restart and install",
    appUpdatesNotAvailable: "No update is available.",
    appUpdatesUnsupported: "Automatic updates are available only for a packaged, installed application.",
    desktopNotifications: "Desktop notifications",
    desktopNotificationsDescription: "Shows local notifications without recording message content.",
    desktopNotificationsTurnCompleted: "Completed responses",
    desktopNotificationsTurnCompletedDescription: "Notify when a Codex response has actually completed.",
    desktopNotificationsApprovalRequested: "Approval requests",
    desktopNotificationsApprovalRequestedDescription: "Notify when an action is waiting for your approval.",
    discordRichPresence: "Show activity in Discord",
    discordRichPresenceDescription: "Publishes only a generic Discord status, without project names or chat content.",
    discordReconnect: "Reconnect Discord",
    developerMode: "Developer mode",
    developerModeDescription: "Enables advanced diagnostic actions.",
    enterKeyBehavior: "Enter key behavior",
    enterKeyBehaviorDescriptions: {
      newline: "Enter always inserts a new line. Ctrl+Enter sends the message.",
      send: "Enter always sends the message. Shift+Enter inserts a new line.",
      smart: "Enter sends single-line messages. After a line break, Enter keeps inserting new lines."
    },
    enterKeyBehaviorOptions: {
      newline: "Always insert a new line",
      send: "Always send the message",
      smart: "Smart behavior"
    },
    versioningVocabulary: "Versioning vocabulary",
    versioningVocabularyDescriptions: {
      simple: "Uses more accessible words like prepare and save.",
      technical: "Uses standard Git vocabulary like stage, commit, and staged."
    },
    versioningVocabularyOptions: {
      simple: "Simplified",
      technical: "Technical"
    },
    openDeveloperTools: "Open console",
    performanceMonitoring: "Monitor performance slowdowns",
    performanceMonitoringDescription: "Automatically detects slowdowns and creates a local diagnostic without recording chat content."
  },
  closeConfirmation: {
    activeTurns: "One or more Codex turns are still running.",
    activeTurnsDetail: "Closing the application will interrupt work currently handled by Codex.",
    description: "Review the items below before leaving the application.",
    pendingProjectActivity: "Project activity is still running or pending.",
    pendingProjectActivityDetail: "A debug session, command, container, or commit draft may still be active or pending.",
    quit: "Quit",
    quitAnyway: "Quit anyway",
    title: "Quit OpenCodexUI?",
    noPendingWork: "No active work was detected, but the application will close."
  },
  shutdown: {
    detail: "Stopping Codex processes and finalizing local data.",
    title: "Closing the application…"
  },
  updates: {
    available: "OpenCodexUI version {{version}} is available.",
    download: "Download",
    downloaded: "Version {{version}} is ready to install.",
    downloading: "Downloading version {{version}}…",
    error: "Something went wrong with the update.",
    errorDetails: "Update error details",
    details: "Details",
    dismiss: "Dismiss",
    install: "Restart and install",
    installing: "Installing the update…",
    installingDetail: "The application will restart automatically when installation finishes. You may be asked for system authorization.",
    retry: "Retry"
  },
  theme: {
    dark: "Dark",
    label: "Theme",
    light: "Light",
    system: "System"
  },
  tabs: {
    closeProject: "Close {{project}}",
    home: "Home",
    label: "Application tabs"
  }
} satisfies TranslationShape<typeof frApp>;
