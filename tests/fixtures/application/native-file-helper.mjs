import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFileSync, existsSync, lstatSync, mkdirSync, readFileSync, rmSync } from "node:fs";
import { isAbsolute, join, relative, sep } from "node:path";

/** Bridges a synthetic POSIX connection to the real Rust file engine in fixture storage. */
export function fileHelperFixture(remote, daemon) {
  if (remote === null || daemon === undefined) return null;
  const runtime = "/home/fixture/.codex/opencodexui-files";
  const physicalRuntime = remote.physical(runtime);

  /** Checks the bytes which the client published, independently of the test process it launches. */
  function verified(path, digest) {
    const file = remote.physical(path);
    return existsSync(file) && lstatSync(file).isFile()
      && createHash("sha256").update(readFileSync(file)).digest("hex") === digest;
  }

  /** Handles the platform probe and the isolated installation steps. */
  function setup(params) {
    const argv = params.command ?? [];
    if (argv.join(" ") === "uname -s -m") return capture("Linux x86_64\n");
    if (argv[0] !== "sh" || argv[3] !== "opencodex-files") return undefined;
    if (argv.length === 5 && argv[4] === "/home/fixture/.codex") {
      mkdirSync(physicalRuntime, { recursive: true });
      return capture(`${runtime}\0`);
    }
    if (params.cwd !== runtime) throw new Error("File helper used the wrong installation directory.");
    if (argv.length === 8) {
      const [, , , , staged, published, digest, family] = argv;
      if (family !== "Linux" || published !== `${runtime}/opencodex-files-${digest}`
        || !staged.startsWith(`${runtime}/.upload-`) || !verified(staged, digest)) {
        throw new Error("Source files helper received the wrong staged executable.");
      }
      if (!existsSync(remote.physical(published))) {
        copyFileSync(remote.physical(staged), remote.physical(published));
      }
      rmSync(remote.physical(staged));
      return capture("", verified(published, digest) ? 0 : 1);
    }
    return capture("", verified(argv[4], argv[5]) ? 0 : 74);
  }

  /** Recognizes the actual launch wrapper before collecting its chunked input. */
  function accepts(params) {
    return params.streamStdin === true && params.command?.[3] === "opencodex-files";
  }

  /** Executes the real shared filesystem engine, preserving simulated source paths in replies. */
  function run(params, input) {
    const [, , launch, , executable, digest, family] = params.command;
    if (params.cwd !== runtime || !launch.includes('exec "$1"') || family !== "Linux") {
      throw new Error("Source file helper must execute its checked absolute path.");
    }
    if (!verified(executable, digest)) return capture("", 74);
    const helper = join(physicalRuntime, process.platform === "win32" ? "test-helper.exe" : "test-helper");
    if (!existsSync(helper)) copyFileSync(daemon, helper);
    const frame = JSON.parse(input.toString("utf8"));
    const request = frame.request;
    if (request.type === "images.read") {
      if (request.path.startsWith("/")) request.path = remote.physical(request.path);
      if (typeof request.projectPath === "string") request.projectPath = remote.physical(request.projectPath);
    } else if (["primaryDirectory", "workspaceDiskUsage", "workspaceChanges"].includes(request.type)) {
      request.path = remote.physical(request.path);
      if (request.operation === "rename") request.destinationPath = remote.physical(request.destinationPath);
    } else {
      request.target.workspacePath = remote.physical(request.target.workspacePath);
    }
    for (const grant of frame.grants) grant.destination = remote.physical(grant.destination);
    const result = spawnSync(helper, ["--source-files-stdio"], {
      input: JSON.stringify(frame), cwd: physicalRuntime, maxBuffer: 16 * 1024 * 1024, timeout: 5000,
      windowsHide: true
    });
    if (result.error !== undefined) throw result.error;
    if (result.status !== 0) throw new Error(result.stderr.toString("utf8"));
    const reply = JSON.parse(result.stdout.toString("utf8"));
    let dropAcknowledgement = null;
    if (request.type === "workspaceFiles.save") {
      dropAcknowledgement = "/drop-file-acknowledgement";
    } else if (request.type === "primaryDirectory" && request.operation === "rename") {
      dropAcknowledgement = "/drop-primary-move-acknowledgement";
    }
    if (dropAcknowledgement !== null && reply.result.Ok !== undefined) {
      const disconnect = remote.physical(dropAcknowledgement);
      if (existsSync(disconnect)) {
        rmSync(disconnect);
        return { disconnect: true };
      }
    }
    const resultValue = reply.result.Ok;
    if (Array.isArray(resultValue)) {
      for (const entry of resultValue) {
        if (typeof entry.linkTarget === "string") entry.linkTarget = sourcePath(entry.linkTarget);
        if (entry.linkAccess !== undefined) entry.linkAccess.destination = sourcePath(entry.linkAccess.destination);
      }
    } else if (typeof resultValue?.destination === "string") {
      resultValue.destination = sourcePath(resultValue.destination);
    }
    return capture(JSON.stringify(reply));
  }

  /** Projects canonical paths back into the fixture's source filesystem. */
  function sourcePath(path) {
    if (!isAbsolute(path)) return path;
    const distance = relative(remote.physical("/"), path);
    if (isAbsolute(distance) || distance === ".." || distance.startsWith(`..${sep}`)) {
      throw new Error("File helper reported a destination outside the fixture.");
    }
    return `/${distance.split(sep).join("/")}`;
  }

  return { setup, accepts, run };
}

/** Uses the buffered process DTO consumed by the native source supervisor. */
function capture(stdout, exitCode = 0) {
  return { stdout, exitCode, stderr: "", stdoutCapReached: false, stderrCapReached: false };
}
