import { PassThrough } from "node:stream";
import { describe, expect, it, vi } from "vitest";
import { ApplicationPipe } from "../src/main/backend/ApplicationPipe.js";

describe("ApplicationPipe", () => {
  it("should correlate a native callback while the original application request waits", async () => {
    const clientInput = new PassThrough();
    const backendInput = new PassThrough();
    const notice = vi.fn();
    const client = new ApplicationPipe(clientInput, backendInput, {
      request: (method) => method === "host.request" ? "/test/project" : undefined,
      notice
    });
    const backend = new ApplicationPipe(backendInput, clientInput, {
      async request(method) {
        if (method === "void") return;
        backend.notify({ type: "event", event: { type: "connection.status", status: "starting" } });
        return await backend.request("host.request", { type: "pickProjectDirectory", mode: "open" });
      }
    });

    try {
      const pendingPick = client.request("request", { type: "projects.pickDirectory" });
      const pendingVoid = client.request("void");

      await expect(pendingVoid).resolves.toBeUndefined();
      await expect(pendingPick).resolves.toBe("/test/project");
      expect(notice).toHaveBeenCalledWith({ type: "event", event: { type: "connection.status", status: "starting" } });
    } finally {
      client.close();
      backend.close();
    }
  });

  it("should reject outstanding and later calls when a pipe closes", async () => {
    const input = new PassThrough();
    const output = new PassThrough();
    const client = new ApplicationPipe(input, output, { request: vi.fn() });
    const call = client.request("request", { type: "projects.list" });

    input.end();

    await expect(call).rejects.toThrow("disconnected");
    await expect(client.request("activity")).rejects.toThrow("disconnected");
  });

  it("should retain a null answer and the message of an application error", async () => {
    const input = new PassThrough();
    const output = new PassThrough();
    const client = new ApplicationPipe(input, output, { request: vi.fn() });
    try {
      const found = client.request("request");
      const refused = client.request("request");

      input.write(JSON.stringify({ kind: "response", id: 2, ok: false, message: "Source is not ready." }) + "\n");
      input.write(JSON.stringify({ kind: "response", id: 1, ok: true, result: null }) + "\n");

      await expect(found).resolves.toBeNull();
      await expect(refused).rejects.toThrow("Source is not ready.");
    } finally {
      client.close();
    }
  });
});
