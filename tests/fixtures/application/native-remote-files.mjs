import { existsSync, lstatSync, mkdirSync, readFileSync, readdirSync, renameSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { windowsSourceFixture } from "./native-windows-source.mjs";

/** Projects source paths into a test-only filesystem for the shared Codex fixture. */
export function remoteFixture(environment) {
  const root = environment.OPENCODEX_TEST_REMOTE_FS;
  if (root === undefined) return null;
  const name = environment.OPENCODEX_TEST_REMOTE_NAME;
  if (name === "win-native") return windowsSourceFixture(root);
  const windows = name === "custom-windows";
  const codexHome = windows ? "Z:\\home\\fixture\\.codex" : "/home/fixture/.codex";
  const project = windows ? "Z:\\workspaces\\Shared Project" : "/workspaces/Shared Project";
  const worktree = windows ? "Z:\\worktrees\\branch" : "/worktrees/branch";
  const common = windows ? project + "\\.git" : project + "/.git";
  const creationLog = join(root, "created-worktrees.json");
  const head = "a".repeat(40);

  function physical(path) {
    if (windows) {
      if (typeof path !== "string" || !/^z:[\\/]/iu.test(path)) {
        throw new Error("Expected a path inside the synthetic Windows volume");
      }
      const components = path.slice(3).split(/[\\/]/u).filter(Boolean);
      if (components.some(component => component === ".." || component.includes(":"))) {
        throw new Error("Synthetic Windows path escaped the volume");
      }
      return join(root, ...components);
    }
    if (typeof path !== "string" || !path.startsWith("/") || path.startsWith("//")
      || path.split("/").some(component => component === ".." || component.includes("\\") || component.includes(":"))) {
      throw new Error("Expected a path inside the synthetic POSIX filesystem");
    }
    return join(root, ...path.split("/").filter(Boolean));
  }

  function initialize() {
    mkdirSync(physical(codexHome), { recursive: true });
    const windowsPlatform = windows || name === "ssh-windows";
    return { codexHome: name === "ssh-windows" ? "Z:\\fixture\\.codex" : codexHome,
      platformFamily: windowsPlatform ? "windows" : "unix", platformOs: windowsPlatform ? "windows" : "linux" };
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
    if (windows && argv.slice(0, 4).join(" ") === "git --no-optional-locks -c core.fsmonitor=false") {
      if (argv[4] === "status") return capture("# branch.oid abc123\0# branch.head fixture-windows\0");
      if (argv[4] === "rev-parse" && argv.at(-1) === "--is-inside-work-tree") return capture("true\r\n");
      if (argv[4] === "rev-parse" && argv.at(-1) === "--git-common-dir") return capture(common + "\r\n");
      if (argv[4] === "remote") return capture("");
      if (argv[4] === "config") return capture("", 1);
      if (argv.slice(4).join(" ") === "worktree list --porcelain -z") {
        const row = value => "worktree " + value.replaceAll("\\", "/") + "\0HEAD " + head + "\0\0";
        return capture(row(project) + row(worktree));
      }
      throw new Error("Unexpected Windows Git fixture arguments: " + argv.slice(4).join(" "));
    }
    if (argv[0] === "env") {
      if (argv.slice(0, 5).join(" ") !== "env GIT_OPTIONAL_LOCKS=0 git -c core.fsmonitor=false") {
        throw new Error("Expected source-owned read-only Git argv");
      }
      switch (argv[5]) {
        case "--no-optional-locks":
          return capture(existsSync(physical(`${params.cwd}/dirty.txt`)) ? "?? dirty.txt\0" : "");
        case "rev-parse":
          if (argv[6] === "--show-toplevel") return capture(`${params.cwd}\n`);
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
        case "worktree": {
          if (argv[6] !== "list") return worktreeLock(argv.slice(6));
          return capture("worktree /workspaces/Shared Project\0HEAD abc123\0branch refs/heads/main\0\0"
            + "worktree /worktrees/branch\0HEAD def456\0branch refs/heads/feature\0\0"
            + createdWorktrees().map(({ destination, branch, locked }) => {
              let lock = "";
              if (locked === "") lock = "locked\0";
              else if (locked !== undefined) lock = `locked ${locked}\0`;
              return `worktree ${destination}\0HEAD ${head}\0${branch}\0${lock}\0`;
            }).join(""));
        }
        case "ls-files": {
          if (argv.slice(6).join(" ") !== "--cached --others --exclude-standard -z") {
            throw new Error("Unexpected Git file inventory arguments.");
          }
          const inventory = JSON.parse(readFileSync(join(root, "fixture-change-inventory.json"), "utf8"));
          return capture(inventory.map(path => path + "\0").join(""));
        }
        case "config": return capture("", 1);
        case "remote": return capture("");
        default: throw new Error("Unexpected Git fixture arguments");
      }
    }
    if (argv[0] === "sh" && argv[3] === "opencodex-remove") {
      const [, , script, , from, admin, expectedHead, receipt, id, force] = argv;
      if (!script.includes('git worktree remove -- "$path"') || !receipt.endsWith(`/${id}`)) {
        throw new Error("Unexpected worktree removal command");
      }
      const entries = createdWorktrees();
      const entry = entries.find(entry => entry.destination === from);
      if (!entry || entry.admin !== admin || expectedHead !== head
          || (force !== "yes" && existsSync(physical(`${from}/dirty.txt`)))) return capture("", 1);
      if (from.endsWith("queued refused")) return capture("", 1);
      renameSync(physical(from), join(root, `retired-${id}`));
      writeFileSync(creationLog, JSON.stringify(entries.filter(candidate => candidate !== entry)));
      writeFileSync(physical(receipt), `${id}\n`, { flag: "wx" });
      if (from.endsWith("remove cut")) return { disconnect: true };
      return capture("");
    }
    if (argv[0] === "sh" && argv[3] === "opencodex-move") {
      const [, , script, , from, destination, admin, expectedHead, expectedBranch] = argv;
      if (!script.includes('exec git worktree move -- "$1" "$2"')) {
        throw new Error("Unexpected worktree move command");
      }
      const entries = createdWorktrees();
      const entry = entries.find(entry => entry.destination === from);
      if (!entry || entry.admin !== admin || expectedHead !== head
          || expectedBranch !== (entry.branch === "detached" ? "" : entry.branch.slice(7))
          || existsSync(physical(destination))) return capture("", 1);
      renameSync(physical(from), physical(destination));
      entry.destination = destination;
      writeFileSync(creationLog, JSON.stringify(entries));
      if (destination.includes("disconnect")) return { disconnect: true };
      return capture("");
    }
    if (argv[0] === "sh" && argv[3] === "opencodex-rebind") {
      const [, , script, , path, expected, updated] = argv;
      if (!script.includes('cmp -s - "$file"') || path !== `${params.cwd}/.codex/config.toml`) {
        throw new Error("Unexpected permission rebind command");
      }
      const bytes = value => Buffer.from([...value.matchAll(/\\0([0-7]{3})/g)].map(match => parseInt(match[1], 8)));
      if (!readFileSync(physical(path)).equals(bytes(expected))) return capture("", 1);
      writeFileSync(physical(path), bytes(updated));
      return capture("");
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
      writeFileSync(physical(`${destination}/.git`), `gitdir: ${admin}\n`);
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

  /** Mirrors Git's disjoint transitions for locking and unlocking registered checkouts. */
  function worktreeLock(args) {
    const [operation, option, reason] = args;
    const entries = createdWorktrees();
    const entry = entries.find(candidate => candidate.destination === args.at(-1));
    if (!entry || args.at(-2) !== "--") return capture("", 1);
    if (operation === "lock" && entry.locked === undefined) {
      entry.locked = option === "--reason" ? reason : "";
    } else if (operation === "unlock" && entry.locked !== undefined) {
      delete entry.locked;
    } else {
      return capture("", 1);
    }
    writeFileSync(creationLog, JSON.stringify(entries));
    return capture("");
  }

  /** Retains Git's observed worktrees across simulated source disconnects. */
  function createdWorktrees() {
    return existsSync(creationLog) ? JSON.parse(readFileSync(creationLog, "utf8")) : [];
  }

  /** Identifies the guarded Windows configuration writer's buffered inputs. */
  function acceptsConfigUpdate(params) {
    const argv = params.command ?? [];
    return windows && argv[0] === "powershell.exe" && argv.at(-2) === "-EncodedCommand"
      && Buffer.from(argv.at(-1), "base64").toString("utf16le").includes("[IO.File]::Replace($temporary, $file, [NullString]::Value)");
  }

  /** Applies a synthetic compare-and-replace on the fixture volume. */
  function updateConfig(params, input) {
    const plan = JSON.parse(Buffer.from(input.toString("utf8"), "base64").toString("utf8"));
    if (plan.path !== params.cwd + "\\.codex\\config.toml") throw new Error("Unexpected Windows config path");
    const file = physical(plan.path);
    if (plan.before !== null && readFileSync(file).toString("base64") !== plan.before) return capture("", 1);
    writeFileSync(file, Buffer.from(plan.contents, "base64"), { flag: plan.before === null ? "wx" : "w" });
    return capture("");
  }

  return { name, physical, initialize, filesystem, processOutput, acceptsConfigUpdate, updateConfig };
}

/** Makes the fixture response match the buffered Codex process contract. */
function capture(stdout, exitCode = 0) {
  return { stdout, exitCode, stderr: "", stdoutCapReached: false, stderrCapReached: false };
}
