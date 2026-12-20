import { describe, expect, it } from "vitest";
import { daemonChatCall, readDaemonChatEvent } from "../src/daemonChat";

describe("daemon source operations", () => {
  it("sends argument vectors and source paths separately from executable options", () => {
    const native = {
      command: ["git", "status", "--", "folder with spaces & あ"],
      cwd: "D:\\Work\\Projet", processHandle: "git", env: { PATH: null },
      streamStdin: true, outputBytesCap: null
    };
    expect(daemonChatCall("process/spawn", native)).toEqual({
      method: "opencodex/process/spawn",
      params: {
        argv: native.command, workingDirectory: native.cwd, processHandle: "git",
        env: { PATH: null }, streamStdin: true, outputBytesCap: null
      }
    });
    expect(daemonChatCall("fs/writeFile", { path: "/répertoire/a", dataBase64: "AAH/" }))
      .toEqual({ method: "opencodex/fs/writeFile", params: { path: "/répertoire/a", dataBase64: "AAH/" } });
  });

  it("preserves process, usage and dictation events for existing subscribers", () => {
    const events = [
      ["process.output", "process/outputDelta", { processHandle: "p", stream: "stdout", deltaBase64: "AAH/" }],
      ["process.exited", "process/exited", { processHandle: "p", exitCode: 5 }],
      ["command.output", "command/exec/outputDelta", { processId: "exec", deltaBase64: "AAH/" }],
      ["realtime.transcriptDelta", "thread/realtime/transcript/delta", { threadId: "t", delta: "Bonjour" }],
      ["account.rateLimitsUpdated", "account/rateLimits/updated", { rateLimits: { primary: null } }]
    ] as const;
    for (const [kind, method, payload] of events) {
      expect(readDaemonChatEvent({ method: "opencodex/source/event", params: { kind, payload } }))
        .toEqual({ method, params: payload });
    }
  });

  it("does not add params for a parameterless source request", () => {
    expect(daemonChatCall("account/rateLimits/read", undefined)).toEqual({
      method: "opencodex/account/rateLimits/read", params: undefined
    });
  });
});
