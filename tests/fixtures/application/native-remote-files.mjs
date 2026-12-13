import { existsSync, lstatSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";

/** Projects source-side POSIX paths into a test-only filesystem for the shared Codex fixture. */
export function remoteFixture(environment) {
  const root = environment.OPENCODEX_TEST_REMOTE_FS;
  if (root === undefined) return null;
  const name = environment.OPENCODEX_TEST_REMOTE_NAME;
  const codexHome = "/home/fixture/.codex";
  const common = "/workspaces/Shared Project/.git";
  const creationLog = join(root, "created-worktrees.json");
  const head = "a".repeat(40);

  function physical(path) {
    if (typeof path !== "string" || !path.startsWith("/") || path.startsWith("//")
      || path.split("/").some(component => component === ".." || component.includes("\\") || component.includes(":"))) {
      throw new Error("Expected a path inside the synthetic POSIX filesystem");
    }
    return join(root, ...path.split("/").filter(Boolean));
  }

  function initialize() {
    mkdirSync(physical(codexHome), { recursive: true });
    const windows = name === "ssh-windows";
    return { codexHome: windows ? "Z:\\fixture\\.codex" : codexHome,
      platformFamily: windows ? "windows" : "unix", platformOs: windows ? "windows" : "linux" };
  }

  /** Responds using real fixture files for metadata, transfer, and directory creation. */
  function filesystem(frame, send) {
    if (!frame.method?.startsWith("fs/")) return false;
    const params = frame.params;
    const path = physical(params.path);
    try {
      let result;
      switch (frame.method) {
        case "fs/getMetadata": {
          const entry = lstatSync(path);
          result = { isDirectory: entry.isDirectory(), isFile: entry.isFile(), isSymlink: entry.isSymbolicLink() };
          break;
        }
        case "fs/createDirectory": mkdirSync(path, { recursive: params.recursive ?? true }); result = {}; break;
        case "fs/writeFile": writeFileSync(path, Buffer.from(params.dataBase64, "base64"), { flag: "wx" }); result = {}; break;
        case "fs/readFile": result = { dataBase64: readFileSync(path).toString("base64") }; break;
        case "fs/readDirectory": result = { entries: readdirSync(path, { withFileTypes: true }).map(entry => ({
          fileName: entry.name, isFile: entry.isFile(), isDirectory: entry.isDirectory()
        })) }; break;
        default: throw new Error("Unexpected filesystem RPC");
      }
      send({ id: frame.id, result });
    } catch (error) {
      send({ id: frame.id, error: { code: -32602, message: error.code ?? error.message } });
    }
    return true;
  }

  /** Emulates source-side Git and exclusive config writes and rejects other shell commands. */
  function processOutput(params) {
    const argv = params.command ?? [];
    if (!lstatSync(physical(params.cwd)).isDirectory()) throw new Error("Process CWD escaped the source fixture");
    if (params.tty === true && argv.join(" ") !== "sh -lc echo fixture preparation") {
      throw new Error("Expected the preparation command to use the source's POSIX shell");
    }
    if (argv[0] === "env") {
      if (argv.slice(0, 5).join(" ") !== "env GIT_OPTIONAL_LOCKS=0 git -c core.fsmonitor=false") {
        throw new Error("Expected source-owned read-only Git argv");
      }
      switch (argv[5]) {
        case "rev-parse":
          if (argv[6] === "--is-inside-work-tree") return capture("true\n");
          if (argv[6] === "--verify") return capture(`${head}\n`);
          if (argv[6] === "--absolute-git-dir") {
            const entry = createdWorktrees().find(entry => entry.destination === params.cwd);
            return capture(`${entry.admin}\n`);
          }
          if (argv[7] === "--git-common-dir") return capture(`${common}\n`);
          return capture(`${params.cwd}/.git/${argv[8]}\n`);
        case "check-ref-format": return capture("");
        case "status": return capture(`# branch.oid abc123\0# branch.head ${name}\0? fixture.txt\0`);
        case "for-each-ref": return capture(`refs/tags/${name}\t${name}\tabc123\t2025-01-01T00:00:00+00:00\n`);
        case "worktree": return capture("worktree /workspaces/Shared Project\0HEAD abc123\0branch refs/heads/main\0\0"
          + "worktree /worktrees/branch\0HEAD def456\0branch refs/heads/feature\0\0"
          + createdWorktrees().map(({ destination, branch }) => `worktree ${destination}\0HEAD ${head}\0${branch}\0\0`).join(""));
        case "config": return capture("", 1);
        case "remote": return capture("");
        default: throw new Error("Unexpected Git fixture arguments");
      }
    }
    if (argv[0] === "sh" && argv[3] === "opencodex-worktree") {
      const [, , script, , destination, repository, id, ...git] = argv;
      if (repository !== common || !script.includes('git "$@"') || !script.includes('opencodexui-creation')
          || git[0] !== "worktree" || git[1] !== "add" || git.at(-2) !== destination || git.at(-1) !== head) {
        throw new Error("Unexpected worktree creation command");
      }
      const entries = createdWorktrees();
      const admin = `${common}/worktrees/${id}`;
      const branch = git[2] === "-b" ? `branch refs/heads/${git[3]}` : "detached";
      mkdirSync(physical(destination));
      mkdirSync(physical(admin), { recursive: true });
      writeFileSync(creationLog, JSON.stringify([...entries, { destination, admin, branch }]));
      if (!destination.endsWith("without receipt")) {
        writeFileSync(physical(`${admin}/opencodexui-creation`), `${id}\n`, { flag: "wx" });
      }
      if (destination.includes("disconnect")) return { disconnect: true };
      return capture("");
    }
    if (argv[0] === "sh" && argv[1] === "-c" && argv[3] === "opencodex") {
      if (argv[5] !== `${params.cwd}/.codex/config.toml` || !argv[2].includes("set -C")) {
        throw new Error("Unexpected config creation command");
      }
      try {
        writeFileSync(physical(argv[5]), argv[4], { flag: "wx" });
        return capture("");
      } catch {
        return capture("", 1);
      }
    }
    return undefined;
  }

  /** Retains Git's observed worktrees across simulated source disconnects. */
  function createdWorktrees() {
    return existsSync(creationLog) ? JSON.parse(readFileSync(creationLog, "utf8")) : [];
  }

  return { name, physical, initialize, filesystem, processOutput };
}

/** Makes the fixture response match the buffered Codex process contract. */
function capture(stdout, exitCode = 0) {
  return { stdout, exitCode, stderr: "", stdoutCapReached: false, stderrCapReached: false };
}
