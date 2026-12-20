import { spawnSync } from "node:child_process";
import { existsSync, lstatSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";

/** Provides one isolated Windows filesystem and native once-per-request process execution. */
export function windowsSourceFixture(root) {
  const codexHome = path.join(root, "codex profile with a longer directory name");
  const localAppData = path.dirname(root);
  const appDataFiles = path.join(localAppData, "OpenCodexUI");

  /** Limits all writes and process working directories to the temporary source. */
  function physical(candidate, allowAncestor = false) {
    if (typeof candidate !== "string" || !path.isAbsolute(candidate) || candidate.split(/[\\/]/u).includes("..")) {
      throw new Error("Expected an absolute native Windows fixture path.");
    }
    const resolved = path.resolve(candidate);
    if (!contains(root, resolved) && !contains(appDataFiles, resolved)
      && !(allowAncestor && contains(resolved, root))) {
      throw new Error("A Windows fixture request escaped the temporary source.");
    }
    return resolved;
  }

  /** Reports a real source path while keeping the emulator's profile isolated. */
  function initialize() {
    mkdirSync(codexHome, { recursive: true });
    return { codexHome, platformFamily: "windows", platformOs: "windows" };
  }

  /** Implements the external file RPCs over the fixture's real Windows files. */
  function filesystem(frame, send) {
    if (!frame.method?.startsWith("fs/")) return false;
    const params = frame.params;
    const filename = physical(params.path, frame.method === "fs/getMetadata");
    try {
      let result;
      switch (frame.method) {
        case "fs/getMetadata": result = metadata(lstatSync(filename)); break;
        case "fs/createDirectory": mkdirSync(filename, { recursive: params.recursive ?? true }); result = {}; break;
        case "fs/writeFile": writeFileSync(filename, Buffer.from(params.dataBase64, "base64"), { flag: "wx" }); result = {}; break;
        case "fs/readFile": result = { dataBase64: readFileSync(filename).toString("base64") }; break;
        case "fs/readDirectory": result = { entries: readdirSync(filename, { withFileTypes: true })
          .map(entry => ({ fileName: entry.name, ...metadata(entry) })) }; break;
        default: throw new Error("Unexpected native Windows filesystem RPC.");
      }
      send({ id: frame.id, result });
    } catch (error) {
      send({ id: frame.id, error: { code: -32602, message: error.code ?? error.message } });
    }
    return true;
  }

  /** Only the known encoded source commands receive forwarded binary stdin. */
  function acceptsWindowsInput(params) {
    return params.streamStdin === true && params.command?.[0] === "powershell.exe"
      && params.command.at(-2) === "-EncodedCommand";
  }

  /** Runs real Git or PowerShell inside the temporary source and forwards its process DTO. */
  function processOutput(params, input) {
    const [executable, ...args] = params.command ?? [];
    if (executable !== "git" && executable !== "powershell.exe") return undefined;
    if (executable === "powershell.exe" && args.at(-2) !== "-EncodedCommand") {
      throw new Error("Expected an encoded PowerShell source script.");
    }
    const result = spawnSync(executable, args, {
      cwd: physical(params.cwd), input, timeout: params.timeoutMs, windowsHide: true,
      maxBuffer: (params.outputBytesCap ?? 2_000_000) + 32_768,
      env: {
        ...process.env,
        LOCALAPPDATA: localAppData,
        GIT_CONFIG_GLOBAL: path.join(root, "empty-git-config"),
        GIT_CONFIG_NOSYSTEM: "1",
        GIT_AUTHOR_DATE: "2025-01-01T00:00:00Z",
        GIT_COMMITTER_DATE: "2025-01-01T00:00:00Z"
      }
    });
    if (result.error !== undefined) throw result.error;
    if (executable === "powershell.exe" && result.status !== 0 && result.status !== 74) {
      console.error("Native Windows fixture PowerShell failure", result.stderr.toString("utf8"));
    }
    const stdout = result.stdout.toString("utf8");
    if (result.status === 0 && lostAck(root, input, stdout)) return { disconnect: true };
    const cap = params.outputBytesCap ?? 2_000_000;
    return {
      exitCode: result.status,
      stdout: result.stdout.subarray(0, cap).toString("utf8"),
      stderr: result.stderr.subarray(0, cap).toString("utf8"),
      stdoutCapReached: result.stdout.length > cap,
      stderrCapReached: result.stderr.length > cap
    };
  }

  return { name: "win-native", physical, initialize, filesystem, processOutput, acceptsWindowsInput };
}

/** Uses the native Windows volume and case rules for fixture containment. */
function contains(root, candidate) {
  const relative = path.relative(root, candidate);
  return !path.isAbsolute(relative) && relative !== ".." && !relative.startsWith(".." + path.sep);
}

/** Converts literal file and link attributes to Codex's metadata result. */
function metadata(entry) {
  return { isDirectory: entry.isDirectory(), isFile: entry.isFile(), isSymlink: entry.isSymbolicLink() };
}

/** Disconnects after an actual source mutation has acknowledged success locally. */
function lostAck(root, input, stdout) {
  if (input === undefined) return false;
  let request;
  let result;
  try {
    request = JSON.parse(input.toString("utf8")).request;
    result = JSON.parse(stdout).result.Ok;
  } catch {
    return false;
  }
  const operation = request?.operation;
  if (request?.type !== "gitWorktree" || result?.exitCode !== 0 || !["create", "move", "remove"].includes(operation)) {
    return false;
  }
  const marker = path.join(root, "disconnect-" + operation);
  if (!existsSync(marker)) return false;
  rmSync(marker);
  return true;
}
