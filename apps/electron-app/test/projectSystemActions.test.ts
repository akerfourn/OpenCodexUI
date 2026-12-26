import { EventEmitter } from "node:events";

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const mocks = vi.hoisted(() => ({
  realpath: vi.fn(),
  spawn: vi.fn(),
  unref: vi.fn(),
  which: vi.fn()
}));

vi.mock("electron", () => ({ shell: { openPath: vi.fn() } }));
vi.mock("node:child_process", () => ({ spawn: mocks.spawn }));
vi.mock("node:fs/promises", () => ({ realpath: mocks.realpath }));
vi.mock("which", () => ({ default: mocks.which }));

import { openProjectTerminal } from "../src/main/projectSystemActions.js";

const originalPlatform = process.platform;

/** Exercises the host's platform selection independently of the test runner OS. */
function setPlatform(platform: NodeJS.Platform): void {
  Object.defineProperty(process, "platform", { value: platform });
}

/** Reproduces the process event that follows an attempted OS launch. */
function childProcess(started = true): EventEmitter {
  const child = Object.assign(new EventEmitter(), { unref: mocks.unref });
  queueMicrotask(() => {
    if (started) child.emit("spawn");
    else child.emit("error", new Error("Terminal executable not found."));
  });
  return child;
}

beforeEach(() => {
  vi.resetAllMocks();
  vi.stubEnv("TERMINAL", undefined);
  mocks.which.mockResolvedValue(null);
  mocks.spawn.mockImplementation(() => childProcess());
});

afterEach(() => {
  setPlatform(originalPlatform);
  vi.unstubAllEnvs();
});

describe("project terminal launch", () => {
  it("should pass the directory and request a new window when the Linux alias points to Ptyxis", async () => {
    setPlatform("linux");
    const directory = "/work/Project's files";
    mocks.which.mockResolvedValue("/usr/bin/x-terminal-emulator");
    mocks.realpath.mockResolvedValue("/usr/bin/ptyxis");

    await openProjectTerminal(directory);

    expect(mocks.spawn.mock.calls).toEqual([[
      "x-terminal-emulator",
      ["--new-window", "--working-directory", directory],
      { cwd: directory, detached: true, stdio: "ignore", windowsHide: false }
    ]]);
    expect(mocks.unref).toHaveBeenCalledOnce();
  });

  it.each(["gnome-terminal", "mate-terminal", "xfce4-terminal"])(
    "should launch %s with its native options when the Linux alias points to its wrapper",
    async (terminal) => {
      setPlatform("linux");
      const directory = "/work/Project's files";
      mocks.which.mockResolvedValue("/usr/bin/x-terminal-emulator");
      mocks.realpath.mockResolvedValue(`/usr/bin/${terminal}.wrapper`);

      await openProjectTerminal(directory);

      expect(mocks.spawn.mock.calls).toEqual([[
        `/usr/bin/${terminal}`,
        ["--window", "--working-directory", directory],
        expect.objectContaining({ cwd: directory })
      ]]);
    }
  );

  it("should use Ptyxis directly when the Linux terminal alias is unavailable", async () => {
    setPlatform("linux");
    mocks.spawn.mockImplementationOnce(() => childProcess(false));
    const directory = "/work/project";

    await openProjectTerminal(directory);

    expect(mocks.spawn.mock.calls.map(([command, args]) => [command, args])).toEqual([
      ["x-terminal-emulator", []],
      ["ptyxis", ["--new-window", "--working-directory", directory]]
    ]);
  });

  it("should keep the configured terminal and pass its working directory", async () => {
    setPlatform("linux");
    vi.stubEnv("TERMINAL", "/opt/terminal-wrapper");
    mocks.which.mockResolvedValue("/opt/terminal-wrapper");
    mocks.realpath.mockResolvedValue("/opt/terminal-wrapper");
    const directory = "/work/project";

    await openProjectTerminal(directory);

    expect(mocks.spawn.mock.calls).toEqual([[
      "/opt/terminal-wrapper", [], expect.objectContaining({ cwd: directory })
    ]]);
  });

  it("should request a new Windows Terminal window in the project directory", async () => {
    setPlatform("win32");
    const directory = String.raw`C:\Projects\Shared Work`;

    await openProjectTerminal(directory);

    expect(mocks.spawn.mock.calls).toEqual([[
      "wt.exe", ["--window", "new", "new-tab", "--startingDirectory", directory],
      expect.objectContaining({ cwd: directory })
    ]]);
  });

  it("should open macOS Terminal in the project directory through AppleScript", async () => {
    setPlatform("darwin");
    vi.stubEnv("SHELL", "/bin/zsh");
    const directory = "/work/Shared Work";

    await openProjectTerminal(directory);

    expect(mocks.spawn.mock.calls).toEqual([[
      "osascript", ["-e", `tell application "Terminal" to do script "cd -- '${directory}' && exec '/bin/zsh'"`],
      expect.objectContaining({ cwd: directory })
    ]]);
  });
});
