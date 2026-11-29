import { normalizeMessageRenderingDefaults } from "@open-codex-ui/opencodex-protocol";
import { normalizeDisabledFileLanguages, normalizeFileLinkGrants } from "@open-codex-ui/opencodex-protocol";
import { DEFAULT_DICTATION_SETTINGS, normalizeDictationSettings } from "@open-codex-ui/opencodex-protocol";
/**
 * Persists OpenCodexUI settings inside Electron's user data directory.
 */
import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";

import type { OpenCodexSettings } from "@open-codex-ui/opencodex-protocol";

/**
 * Default settings applied when no user configuration has been saved yet.
 */
export const defaultSettings: OpenCodexSettings = {
  messageRendering: normalizeMessageRenderingDefaults(),
  chatVisualizationsEnabled: true,
  fileOpeningMode: "integrated",
  folderOpeningMode: "external",
  dictation: { ...DEFAULT_DICTATION_SETTINGS },
  workspaceRoots: [],
  codexCommand: "codex",
  codexReleaseCheck: {
    latestVersion: null,
    checkedAt: null,
    error: null
  },
  defaultSourceId: null,
  defaultUsageLimitId: null,
  defaultModel: null,
  defaultReasoningEffort: "medium",
  commitMessageModel: null,
  commitMessageReasoningEffort: "medium",
  commitMessageLanguage: "en",
  showActivityPanel: true,
  experimentalApi: true,
  allowTurnSteering: false,
  language: "system",
  colorScheme: "system",
  enterKeyBehavior: "newline",
  versioningVocabulary: "simple",
  desktopNotifications: {
    turnCompleted: false,
    approvalRequested: false
  },
  discordRichPresenceEnabled: true,
  onboardingCompleted: false,
  allowOutdatedCodex: false,
  allowPrereleaseUpdates: false,
  developerMode: false,
  performanceMonitoringEnabled: true,
  advancedPerformanceMonitoringEnabled: false
};

/**
 * Loads and saves the desktop application's persisted settings file.
 */
export class SettingsStore {
  private readonly settingsPath: string;

  /**
   * Creates a settings store rooted in the Electron user data directory.
   *
   * @param userDataPath Electron user data directory for the current profile.
   */
  constructor(userDataPath: string) {
    this.settingsPath = path.join(userDataPath, "settings.json");
  }

  /**
   * Reads persisted settings and merges them with the application defaults.
   *
   * @returns Promise resolved with the effective settings object.
   */
  async load(): Promise<OpenCodexSettings> {
    try {
      const content = await readFile(this.settingsPath, "utf8");
      return normalizeSavedSettings(JSON.parse(content) as unknown);
    } catch {
      return defaultSettings;
    }
  }

  /**
   * Persists the provided settings to disk.
   *
   * @param settings Settings snapshot to store.
   * @returns Promise resolved once the settings file has been written.
   */
  async save(settings: OpenCodexSettings): Promise<void> {
    await mkdir(path.dirname(this.settingsPath), { recursive: true });
    await writeFile(this.settingsPath, `${JSON.stringify(settings, null, 2)}\n`, "utf8");
  }
}

/** Converts saved settings from either transport to the current application shape. */
export function normalizeSavedSettings(value: unknown): OpenCodexSettings {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return defaultSettings;
  const parsed = value as Partial<OpenCodexSettings>;
  const settings: OpenCodexSettings = {
    ...defaultSettings,
    ...parsed,
    messageRendering: normalizeMessageRenderingDefaults(parsed.messageRendering),
    chatVisualizationsEnabled: parsed.chatVisualizationsEnabled !== false,
    folderOpeningMode: parsed.folderOpeningMode === "system" ? "system" : "external",
    fileOpeningMode: parsed.fileOpeningMode === "external" ? "external" : "integrated",
    fileLinkGrants: normalizeFileLinkGrants(parsed.fileLinkGrants),
    disabledFileLanguages: normalizeDisabledFileLanguages(parsed.disabledFileLanguages),
    dictation: normalizeDictationSettings(parsed.dictation),
    codexReleaseCheck: { ...defaultSettings.codexReleaseCheck, ...parsed.codexReleaseCheck },
    desktopNotifications: { ...defaultSettings.desktopNotifications, ...parsed.desktopNotifications }
  };
  if (!settings.developerMode || !settings.performanceMonitoringEnabled) {
    settings.advancedPerformanceMonitoringEnabled = false;
  }
  return settings;
}
