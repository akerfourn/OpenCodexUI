import { spawn, type SpawnOptionsWithoutStdio } from "node:child_process";
import { availableParallelism } from "node:os";
import { resolveCodexCommand, type ProcessFactory, type ProcessLike } from "@open-codex-ui/codex-rpc";
import type { CachedSource } from "@open-codex-ui/opencodex-cache";
import type { SourceResourceSettings } from "@open-codex-ui/opencodex-protocol";
import { requireSourceResourceSupport } from "./resourceCapabilities.js";
import { windowsCommandLine, windowsResourceLaunch } from "./windowsResourceLauncher.js";

/** Launches a resolved source command with its existing environment and process policy. */
export type SourceProcessLauncher = (command: string, args: string[], options?: SpawnOptionsWithoutStdio) => ProcessLike;

/** Launches a POSIX tree with inherited niceness and, on Linux, a collective cgroup CPU quota. */
export function posixResourceCommand(
  command: string,
  args: string[],
  resources: SourceResourceSettings,
  cpuCount: number = availableParallelism()
): { command: string; args: string[] } {
  let executable = command;
  let argumentsList = [...args];
  if (resources.priority !== "normal") {
    let increment = "10";
    if (resources.priority === "idle") increment = "19";
    argumentsList = ["-n", increment, executable, ...argumentsList];
    executable = "/usr/bin/nice";
  }
  if (resources.cpuLimitPercent !== null) {
    const groupProperties: string[] = [];
    // Niceness alone cannot lower an isolated cgroup's share relative to sibling groups.
    if (resources.priority === "low") groupProperties.push("--property=CPUWeight=25");
    if (resources.priority === "idle") groupProperties.push("--property=CPUWeight=1");
    argumentsList = ["--user", "--scope", "--quiet", "--collect", "--expand-environment=no",
      ...groupProperties, `--property=CPUQuota=${resources.cpuLimitPercent * cpuCount}%`, "--", executable, ...argumentsList];
    executable = "systemd-run";
  }
  return { command: executable, args: argumentsList };
}

/** Applies source limits and optionally owns an intermediate relay's Windows process tree. */
export async function createSourceResourceProcessFactory(
  source: CachedSource,
  ownWindowsTree = false,
  launchProcess?: SourceProcessLauncher
): Promise<ProcessFactory | undefined> {
  if (source.kind !== "local") return undefined;
  const resources = source.settings.resources;
  await requireSourceResourceSupport(source.kind, resources);
  const policy = { priority: resources?.priority ?? "normal", cpuLimitPercent: resources?.cpuLimitPercent ?? null };
  const hasLimits = policy.priority !== "normal" || policy.cpuLimitPercent !== null;
  if (!hasLimits && !(ownWindowsTree && process.platform === "win32")) return launchProcess;
  const launch = launchProcess ?? spawnSourceProcess;
  return (command, args) => {
    const resolved = resolveCodexCommand(command, args);
    if (process.platform === "win32") {
      const processCommand = windowsResourceLaunch(windowsCommandLine(resolved.command, resolved.args, resolved.shell),
        policy.priority, policy.cpuLimitPercent);
      return launch(processCommand.command, processCommand.args, processCommand.options);
    }
    const processCommand = posixResourceCommand(resolved.command, resolved.args, policy);
    return launch(processCommand.command, processCommand.args);
  };
}

/** Opens a native process for the compatibility runtime. */
function spawnSourceProcess(command: string, args: string[], options?: SpawnOptionsWithoutStdio): ProcessLike {
  return spawn(command, args, { ...options, stdio: ["pipe", "pipe", "pipe"] });
}
