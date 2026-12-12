/** Backend available to the Electron host. */
export type OpenCodexBackendMode = "daemon" | "legacy" | "rust";

/** Saved selection, running backend and optional environment override. */
export interface OpenCodexBackendPreferences {
  backend: OpenCodexBackendMode;
  runningBackend: OpenCodexBackendMode;
  environmentOverride: OpenCodexBackendMode | null;
}

/** Recognizes supported backend values from untyped inputs. */
export function isBackendMode(value: unknown): value is OpenCodexBackendMode {
  return value === "daemon" || value === "legacy" || value === "rust";
}
