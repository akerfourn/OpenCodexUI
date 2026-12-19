import { EventEmitter } from "node:events";
import { join, resolve } from "node:path";

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { buildRustDaemon, buildSourceFiles, stageSourceFiles } from "../scripts/build-daemon.mjs";

const mocks = vi.hoisted(() => ({
  cargoVersion: vi.fn(),
  spawn: vi.fn(),
  mkdir: vi.fn(),
  copyFile: vi.fn(),
  stat: vi.fn()
}));

vi.mock("node:child_process", async () => {
  const { promisify } = await import("node:util");
  return {
    execFile: Object.assign(vi.fn(), { [promisify.custom]: mocks.cargoVersion }),
    spawn: mocks.spawn
  };
});

vi.mock("node:fs/promises", () => ({ mkdir: mocks.mkdir, copyFile: mocks.copyFile, stat: mocks.stat }));

describe("Rust daemon build", () => {
  const cargoHome = resolve("tools", "cargo home");
  const executable = process.platform === "win32" ? "cargo.exe" : "cargo";
  const rustupCargo = join(cargoHome, "bin", executable);

  beforeEach(() => {
    vi.resetAllMocks();
    vi.stubEnv("CARGO", undefined);
    vi.stubEnv("CARGO_BUILD_TARGET", undefined);
    vi.stubEnv("CARGO_HOME", cargoHome);
    mocks.cargoVersion.mockResolvedValue({ stdout: "host: x86_64-pc-windows-msvc\n" });
    mocks.spawn.mockImplementation(() => {
      const child = new EventEmitter();
      queueMicrotask(() => child.emit("exit", 0, null));
      return child;
    });
  });

  afterEach(() => {
    vi.unstubAllEnvs();
  });

  it("should build with Rustup's Cargo when Cargo is missing from PATH", async () => {
    mocks.cargoVersion.mockRejectedValueOnce(Object.assign(new Error("spawn cargo ENOENT"), { code: "ENOENT" }));

    await buildRustDaemon("win32", "x64", "daemon-output");

    expect(mocks.cargoVersion.mock.calls.map(([command]) => command)).toEqual(["cargo", rustupCargo]);
    expect(mocks.spawn).toHaveBeenCalledWith(rustupCargo, expect.arrayContaining(["build"]), expect.any(Object));
  });

  it("should use the configured Cargo executable for the probe and build", async () => {
    const configuredCargo = resolve("custom-toolchain", executable);
    vi.stubEnv("CARGO", configuredCargo);

    await buildRustDaemon("win32", "x64", "daemon-output");

    expect(mocks.cargoVersion.mock.calls.map(([command]) => command)).toEqual([configuredCargo]);
    expect(mocks.spawn).toHaveBeenCalledWith(configuredCargo, expect.arrayContaining(["build"]), expect.any(Object));
  });

  it("should report how to configure Cargo when both launch attempts fail", async () => {
    mocks.cargoVersion.mockRejectedValue(Object.assign(new Error("Cargo missing"), { code: "ENOENT" }));

    await expect(buildRustDaemon("win32", "x64", "daemon-output")).rejects.toThrow("Set CARGO to Cargo's full path");

    expect(mocks.spawn).not.toHaveBeenCalled();
  });

  it("should place each source helper beside the daemon in its platform directory", async () => {
    mocks.stat.mockResolvedValue({ isFile: () => true, size: 100 });

    await stageSourceFiles("daemon-output", true);

    const root = join("daemon-output", "source-files");
    expect(mocks.copyFile.mock.calls.map(([, destination]) => destination)).toEqual([
      join(root, "darwin-arm64", "opencodex-files"),
      join(root, "darwin-x64", "opencodex-files"),
      join(root, "linux-arm64", "opencodex-files"),
      join(root, "linux-x64", "opencodex-files"),
      join(root, "win32-arm64", "opencodex-files.exe"),
      join(root, "win32-x64", "opencodex-files.exe")
    ]);
  });

  it("should stage the Windows executable from the native Cargo output", async () => {
    await buildSourceFiles("win32-x64");

    expect(mocks.spawn.mock.calls[0][1]).not.toContain("--target");
    expect(mocks.copyFile).toHaveBeenCalledWith(
      expect.stringContaining(join("target", "release", "opencodex-files.exe")),
      expect.stringContaining(join("source-files", "win32-x64", "opencodex-files.exe"))
    );
  });

  it("should reject a release whose source helper resources are incomplete", async () => {
    mocks.stat.mockRejectedValue(Object.assign(new Error("Missing helper"), { code: "ENOENT" }));

    await expect(stageSourceFiles("daemon-output", true)).rejects.toThrow("Source file helper darwin-arm64");

    expect(mocks.copyFile).not.toHaveBeenCalled();
  });
});
