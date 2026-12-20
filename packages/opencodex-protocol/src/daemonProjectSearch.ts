import type { OpenCodexFileSearchResult, OpenCodexSkillSearchResult } from "./messages.js";

/** Ranked files returned by the source's indexed search. */
export interface DaemonFileSearchResults {
  files: OpenCodexFileSearchResult[];
}

/** Enabled skills for one project directory, before composer ranking. */
export interface DaemonProjectSkills {
  skills: OpenCodexSkillSearchResult[];
}
