import { describe, expect, it, vi } from "vitest";
import type { OpenCodexAppUpdateState } from "@open-codex-ui/opencodex-protocol";
import { AppUpdateStore } from "../src/stores/app/AppUpdateStore";

describe("update installation feedback", () => {
  it("should show progress immediately and prevent duplicate requests while IPC is pending", async () => {
    let resolve!: (state: OpenCodexAppUpdateState) => void;
    const request = vi.fn(() => new Promise<OpenCodexAppUpdateState>((done) => { resolve = done; }));
    const reportError = vi.fn();
    const store = new AppUpdateStore({ request: request as never, reportError });
    store.handleEvent({ type: "app.update.state", state: { ...store.state, isSupported: true, status: "downloaded" } });
    store.install();
    expect(store.state.status).toBe("installing");
    store.install();
    await store.check();
    await store.download();
    expect(request).toHaveBeenCalledOnce();
    const acknowledgement = { ...store.state };
    const failed = { ...store.state, status: "downloaded" as const, errorMessage: "authorization cancelled" };
    store.handleEvent({ type: "app.update.state", state: failed });
    store.handleEvent({ type: "app.update.state", state: failed });
    resolve(acknowledgement);
    await Promise.resolve();

    expect(store.state).toMatchObject({ status: "downloaded", errorMessage: "authorization cancelled" });
    expect(reportError).toHaveBeenCalledOnce();
    expect(reportError).toHaveBeenCalledWith("authorization cancelled", { requestType: "app.update.install" });
    store.install();
    expect(request).toHaveBeenCalledTimes(2);
  });

  it("should remove installation progress after an IPC failure", async () => {
    const request = vi.fn().mockRejectedValue(new Error("host unavailable"));
    const store = new AppUpdateStore({ request });
    store.handleEvent({ type: "app.update.state", state: { ...store.state, isSupported: true, status: "downloaded" } });
    store.install();
    await vi.waitFor(() => expect(store.state.status).toBe("error"));
    expect(store.state.errorMessage).toBe("host unavailable");
  });
});
