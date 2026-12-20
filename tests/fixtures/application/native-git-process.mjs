import { spawnSync } from "node:child_process";
import { realpathSync } from "node:fs";
import { basename, isAbsolute, join, relative, sep } from "node:path";

/** Executes Git in a disposable test checkout when the stdio test opts in. */
export function gitProcessOutput(params, remote, input) {
  const root = process.env.OPENCODEX_TEST_GIT_ROOT;
  if (root === undefined) return undefined;

  const command = params.command ?? [];
  const gitIndex = remote === null ? 0 : 2;
  const executable = command[gitIndex];
  if (typeof executable !== "string" || !/^git(?:\.exe)?$/iu.test(basename(executable))) return undefined;

  const checkout = remote === null ? params.cwd : remote.physical(params.cwd);
  const location = relative(realpathSync(root), realpathSync(checkout));
  if (isAbsolute(location) || location === ".." || location.startsWith(`..${sep}`)) {
    throw new Error("Git fixture cwd must belong to the temporary profile.");
  }

  const cap = params.outputBytesCap ?? 2_000_000;
  const result = spawnSync("git", command.slice(gitIndex + 1), {
    cwd: checkout,
    input,
    timeout: params.timeoutMs,
    maxBuffer: cap + 1024 * 1024,
    env: {
      ...process.env,
      GIT_CONFIG_GLOBAL: join(root, "empty-git-config"),
      GIT_CONFIG_NOSYSTEM: "1",
      GIT_AUTHOR_DATE: "2025-01-01T00:00:00Z",
      GIT_COMMITTER_DATE: "2025-01-01T00:00:00Z"
    }
  });
  if (result.error !== undefined) throw result.error;
  return {
    exitCode: result.status ?? -1,
    stdout: result.stdout.subarray(0, cap).toString("utf8"),
    stderr: result.stderr.subarray(0, cap).toString("utf8"),
    stdoutCapReached: result.stdout.length > cap,
    stderrCapReached: result.stderr.length > cap
  };
}
