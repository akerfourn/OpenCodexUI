import type { OpenCodexModel } from "./messages.js";

/** Model metadata for the source that owns this daemon session. */
export interface DaemonModelListPage {
  models: OpenCodexModel[];
  nextCursor: string | null;
}
