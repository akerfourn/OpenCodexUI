/**
 * Provides native host actions for local project folders.
 */
import { shell } from "electron";
import { spawn } from "node:child_process";
import { realpath } from "node:fs/promises";
import { basename, dirname, join, resolve, win32 } from "node:path";
import which from "which";

type TerminalCommand = {
  command: string;
  args: string[];
};

/**
 * Opens a project folder with the operating system's default file manager.
 *
 * @param projectPath Absolute project folder path.
 * @returns Promise resolved after the host accepts the path.
 */
export async function openProjectFolder(projectPath: string): Promise<void> {
  const errorMessage = await shell.openPath(projectPath);

  if (errorMessage.length > 0) {
    throw new Error(`Unable to open project folder: ${errorMessage}`);
  }
}

/**
 * Opens a terminal window with the project folder as its working directory.
 *
 * @param projectPath Absolute project folder path.
 * @returns Promise resolved after a terminal process has been started.
 */
export async function openProjectTerminal(projectPath: string): Promise<void> {
  const terminalCommands = createTerminalCommands(projectPath);

  for (const terminalCommand of terminalCommands) {
    const { command, args } = await resolveTerminalCommand(terminalCommand, projectPath);
    const started = await spawnDetachedProcess(command, args, projectPath);

    if (started) {
      return;
    }
  }

  throw new Error("No supported terminal application was found.");
}

/**
 * Builds platform-specific terminal commands ordered from preferred to fallback.
 *
 * @param projectPath Absolute project folder path.
 * @returns Candidate terminal commands.
 */
function createTerminalCommands(projectPath: string): TerminalCommand[] {
  const configuredTerminal = process.env.TERMINAL?.trim();
  const configuredCommands = configuredTerminal === undefined || configuredTerminal.length === 0
    ? []
    : [{ command: configuredTerminal, args: [] }];

  if (process.platform === "win32") {
    return [
      ...configuredCommands,
      { command: "wt.exe", args: [] },
      { command: process.env.ComSpec ?? "cmd.exe", args: ["/K"] }
    ];
  }

  if (process.platform === "darwin") {
    return [
      ...configuredCommands,
      createMacTerminalCommand(projectPath)
    ];
  }

  const linuxTerminals = [
    "x-terminal-emulator", "ptyxis", "gnome-terminal", "konsole",
    "xfce4-terminal", "mate-terminal", "kitty", "alacritty"
  ];
  return [...configuredCommands, ...linuxTerminals.map((command) => ({ command, args: [] }))];
}

/** Resolves the terminal executable and the options for opening a project window. */
async function resolveTerminalCommand(candidate: TerminalCommand, projectPath: string): Promise<TerminalCommand> {
  const { command } = candidate;
  if (process.platform === "win32") {
    const name = win32.basename(command).toLowerCase();
    if (name === "wt" || name === "wt.exe") {
      return { command, args: ["--window", "new", "new-tab", "--startingDirectory", projectPath] };
    }
    return candidate;
  }
  if (process.platform === "darwin") return candidate;

  // Debian alternatives may point at a wrapper that filters native terminal options.
  const launcher = command.includes("/") ? resolve(projectPath, command) : command;
  const executable = await which(launcher, { nothrow: true });
  const target = executable === null ? launcher : await realpath(executable).catch(() => executable);
  const name = basename(target);
  const wrappedTerminal = /^(gnome-terminal|xfce4-terminal|mate-terminal)\.wrapper$/u.exec(name)?.[1];
  const args = linuxTerminalArguments(wrappedTerminal ?? name, projectPath)
    ?? linuxTerminalArguments(basename(launcher), projectPath);
  if (args === null) return candidate;
  return { command: wrappedTerminal === undefined ? command : join(dirname(target), wrappedTerminal), args };
}

/** Uses the native directory flags of supported desktop terminals. */
function linuxTerminalArguments(name: string, projectPath: string): string[] | null {
  switch (name) {
    case "ptyxis":
      return ["--new-window", "--working-directory", projectPath];
    case "gnome-terminal":
    case "xfce4-terminal":
    case "mate-terminal":
      return ["--window", "--working-directory", projectPath];
    case "alacritty":
      return ["--working-directory", projectPath];
    case "konsole":
      return ["--workdir", projectPath];
    case "kitty":
      return ["--directory", projectPath];
    default:
      return null;
  }
}

/**
 * Creates an AppleScript command that opens the default macOS Terminal at a path.
 *
 * @param projectPath Absolute project folder path.
 * @returns Terminal command descriptor.
 */
function createMacTerminalCommand(projectPath: string): TerminalCommand {
  const shellPath = process.env.SHELL ?? "/bin/zsh";
  const shellCommand = `cd -- ${quotePosixArgument(projectPath)} && exec ${quotePosixArgument(shellPath)}`;
  const appleScript = `tell application "Terminal" to do script "${escapeAppleScriptString(shellCommand)}"`;

  return {
    command: "osascript",
    args: ["-e", appleScript]
  };
}

/**
 * Starts a detached process and reports whether the operating system accepted it.
 *
 * @param command Executable name or path.
 * @param args Executable arguments.
 * @param cwd Working directory for the new process.
 * @returns Whether the process emitted a successful spawn event.
 */
function spawnDetachedProcess(command: string, args: string[], cwd: string): Promise<boolean> {
  return new Promise((resolve) => {
    const child = spawn(command, args, {
      cwd,
      detached: true,
      stdio: "ignore",
      windowsHide: false
    });

    child.once("error", () => resolve(false));
    child.once("spawn", () => {
      child.unref();
      resolve(true);
    });
  });
}

/**
 * Quotes one argument for a POSIX shell command.
 *
 * @param value Argument value.
 * @returns Safely single-quoted argument.
 */
function quotePosixArgument(value: string): string {
  return `'${value.replaceAll("'", "'\\''")}'`;
}

/**
 * Escapes a value for an AppleScript string literal.
 *
 * @param value String value.
 * @returns AppleScript-compatible string content.
 */
function escapeAppleScriptString(value: string): string {
  return value.replaceAll("\\", "\\\\").replaceAll('"', '\\"');
}
