import { execFile, spawn } from "node:child_process";
import { copyFile, mkdir, stat } from "node:fs/promises";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { promisify } from "node:util";

const appRoot = fileURLToPath(new URL("../", import.meta.url));
const rustRoot = fileURLToPath(new URL("../../../rust/", import.meta.url));
const execFileAsync = promisify(execFile);
const sourceFilesRoot = join(appRoot, "build", "source-files");
const sourceFilesTargets = {
  "darwin-arm64": "aarch64-apple-darwin",
  "darwin-x64": "x86_64-apple-darwin",
  "linux-arm64": "aarch64-unknown-linux-musl",
  "linux-x64": "x86_64-unknown-linux-musl",
  "win32-arm64": "aarch64-pc-windows-msvc",
  "win32-x64": "x86_64-pc-windows-msvc"
};

const rustTargets = {
  darwin: {
    arm64: "aarch64-apple-darwin",
    x64: "x86_64-apple-darwin"
  },
  linux: {
    arm64: "aarch64-unknown-linux-gnu",
    armv7l: "armv7-unknown-linux-gnueabihf",
    ia32: "i686-unknown-linux-gnu",
    x64: "x86_64-unknown-linux-gnu"
  },
  win32: {
    arm64: "aarch64-pc-windows-msvc",
    ia32: "i686-pc-windows-msvc",
    x64: "x86_64-pc-windows-msvc"
  }
};

/** Builds the daemon for the requested Electron target and stages the executable. */
export async function buildRustDaemon(
  platform = process.platform,
  arch = process.arch,
  destination = join(appRoot, "build", "daemon", "dev")
) {
  const target = rustTargets[platform]?.[arch];
  if (target === undefined) {
    throw new Error(`No Rust daemon target is configured for ${platform}/${arch}.`);
  }

  const targetDirectory = join(rustRoot, "target");
  const { cargo, hostTarget } = await findCargo();
  // Native builds use the shorter output path needed by MSVC in deep worktrees.
  const isNative = target === hostTarget && process.env.CARGO_BUILD_TARGET === undefined;
  const args = ["build", "--package", "opencodex-daemon", "--locked", "--release", "--target-dir", targetDirectory];
  if (!isNative) args.push("--target", target);

  await runCargo(cargo, args);

  const executable = platform === "win32" ? "opencodex-daemon.exe" : "opencodex-daemon";
  const outputDirectory = isNative ? targetDirectory : join(targetDirectory, target);
  await mkdir(destination, { recursive: true });
  await copyFile(join(outputDirectory, "release", executable), join(destination, executable));
}

/** Prepares the resource folder for the platform and architecture electron-builder is packing. */
export async function beforePack(context) {
  const { Arch } = await import("electron-builder");
  const arch = Arch[context.arch];
  const os = context.packager.platform.buildConfigurationKey;
  const destination = join(appRoot, "build", "daemon", os, arch);
  await buildRustDaemon(context.electronPlatformName, arch, destination);
  await stageSourceFiles(destination, process.env.OPENCODEX_REQUIRE_SOURCE_FILES === "1");
}

/** Builds one self-contained source helper without pulling in the desktop daemon. */
export async function buildSourceFiles(platform) {
  const target = Object.hasOwn(sourceFilesTargets, platform) ? sourceFilesTargets[platform] : undefined;
  if (target === undefined) throw new Error(`No source file helper target is configured for ${platform}.`);
  const { cargo, hostTarget } = await findCargo();
  const targetDirectory = join(rustRoot, "target");
  const isNative = target === hostTarget && process.env.CARGO_BUILD_TARGET === undefined;
  const targetArgs = isNative ? [] : ["--target", target];
  await runCargo(cargo, [
    "rustc", "--package", "opencodex-files", "--locked", "--release", ...targetArgs,
    "--target-dir", targetDirectory, "--bin", "opencodex-files", "--", "-C", "strip=symbols"
  ]);
  const executable = sourceFilesExecutable(platform);
  const outputDirectory = isNative ? targetDirectory : join(targetDirectory, target);
  const directory = join(sourceFilesRoot, platform);
  await mkdir(directory, { recursive: true });
  await copyFile(join(outputDirectory, "release", executable), join(directory, executable));
}

/** Stages the platform-specific binaries next to the executable that deploys them. */
export async function stageSourceFiles(
  destination = join(appRoot, "build", "daemon", "dev"),
  required = false
) {
  for (const platform of Object.keys(sourceFilesTargets)) {
    const executable = sourceFilesExecutable(platform);
    const source = join(sourceFilesRoot, platform, executable);
    const info = await stat(source).catch(error => {
      if (error.code === "ENOENT") return null;
      throw error;
    });
    if (info === null && !required) continue;
    if (info === null || !info.isFile() || info.size === 0 || info.size > 8 * 1024 * 1024) {
      throw new Error(`Source file helper ${platform} is missing or invalid.`);
    }
    const folder = join(destination, "source-files", platform);
    await mkdir(folder, { recursive: true });
    await copyFile(source, join(folder, executable));
  }
}

/** Keeps the executable name of the bundled source target. */
function sourceFilesExecutable(platform) {
  return platform.startsWith("win32-") ? "opencodex-files.exe" : "opencodex-files";
}

/** Finds Cargo and reads its host target using the workspace's toolchain. */
async function findCargo() {
  const configuredCargo = process.env.CARGO;
  const cargoHome = process.env.CARGO_HOME ?? join(homedir(), ".cargo");
  const executable = process.platform === "win32" ? "cargo.exe" : "cargo";
  const rustupCargo = resolve(rustRoot, cargoHome, "bin", executable);
  const candidates = configuredCargo === undefined ? ["cargo", rustupCargo] : [configuredCargo];

  let missingCargo;
  for (const cargo of candidates) {
    try {
      const { stdout } = await execFileAsync(cargo, ["--version", "--verbose"], {
        cwd: rustRoot,
        windowsHide: true
      });
      return { cargo, hostTarget: stdout.match(/^host: (.+)$/m)?.[1] };
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
      missingCargo = error;
    }
  }

  throw new Error("Cargo could not be found. Set CARGO to Cargo's full path or install Rust with rustup.", {
    cause: missingCargo
  });
}

/** Runs Cargo from the workspace so rustup resolves its pinned toolchain. */
async function runCargo(cargo, args) {
  await new Promise((resolve, reject) => {
    const child = spawn(cargo, args, { cwd: rustRoot, stdio: "inherit", windowsHide: true });
    child.once("error", (error) => {
      reject(new Error("Unable to launch Cargo to build the Rust daemon.", { cause: error }));
    });
    child.once("exit", (code, signal) => {
      if (code === 0) {
        resolve();
        return;
      }

      reject(new Error(`Rust daemon build failed (exit code ${code}, signal ${signal}).`));
    });
  });
}

if (process.argv[1] !== undefined && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) {
  await buildSourceFiles(process.argv[2]);
}
