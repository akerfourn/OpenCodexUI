// @vitest-environment jsdom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { describe, expect, it, vi } from "vitest";

import type { RemoteAccessRequest, RemoteAccessState } from "@open-codex-ui/opencodex-protocol";
import { HomeRemoteAccessSettings } from "../src/components/home/HomeRemoteAccessSettings";
import type { RootStore } from "../src/stores/RootStore";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string, values?: { account?: string }) => values?.account ?? key })
}));

describe("Remote access settings", () => {
  it("should wait for local confirmation after the browser approves a device", async () => {
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
    vi.useFakeTimers();
    const container = document.body.appendChild(document.createElement("div"));
    const renderer = createRoot(container);
    const relayUrl = "http://127.0.0.1:8765/";
    let remote: RemoteAccessState = {
      connection: "disconnected",
      pending: null,
      paired: null,
      sharingMode: "selected",
      shareCommandDetails: false,
      sharedProjectIds: []
    };
    const request = vi.fn(async (action: RemoteAccessRequest): Promise<RemoteAccessState> => {
      if (action.type === "remoteAccess.begin") {
        remote = {
          ...remote,
          pending: { relayUrl, userCode: "ABCD-EFGH", account: null, unavailable: false }
        };
      }
      if (action.type === "remoteAccess.activate") {
        remote = {
          ...remote,
          connection: "online",
          pending: null,
          paired: { relayUrl, account: "owner", label: "Studio", autoConnect: action.enabled }
        };
      }
      if (action.type === "remoteAccess.setSharingMode") {
        remote = { ...remote, sharingMode: action.mode };
      }
      if (action.type === "remoteAccess.setCommandDetailsSharing") {
        remote = { ...remote, shareCommandDetails: action.enabled };
      }
      return remote;
    });
    const store = { request, openExternalLink: vi.fn() } as unknown as RootStore;

    try {
      await act(async () => renderer.render(<HomeRemoteAccessSettings store={store} />));
      const field = container.querySelector<HTMLInputElement>('input[type="url"]')!;
      const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
      await act(async () => {
        setValue.call(field, relayUrl);
        field.dispatchEvent(new Event("input", { bubbles: true }));
      });
      await act(async () => container.querySelector<HTMLButtonElement>('button[type="submit"]')!.click());

      expect(container.textContent).toContain("ABCD-EFGH");
      expect(findButton(container, "remoteAccess.activate")).toBeUndefined();
      expect(request).toHaveBeenCalledWith({ type: "remoteAccess.begin", label: "OpenCodexUI", relayUrl });

      remote = { ...remote, pending: { ...remote.pending!, account: "owner" } };
      await act(async () => vi.advanceTimersByTimeAsync(2500));

      expect(container.textContent).toContain("owner");
      expect(request).not.toHaveBeenCalledWith(expect.objectContaining({ type: "remoteAccess.activate" }));
      await act(async () => findButton(container, "remoteAccess.activate")!.click());

      expect(request).toHaveBeenCalledWith({ type: "remoteAccess.activate", enabled: false });
      expect(container.textContent).toContain("remoteAccess.connection.online");
      expect(container.textContent).not.toContain("ABCD-EFGH");

      const selected = container.querySelector<HTMLInputElement>('input[type="radio"][value="selected"]')!;
      const all = container.querySelector<HTMLInputElement>('input[type="radio"][value="allExceptExcluded"]')!;
      expect(selected.checked).toBe(true);
      expect(container.querySelector('input[type="checkbox"]:not([role="switch"])')).toBeNull();
      await act(async () => all.click());

      expect(request).toHaveBeenCalledWith({ type: "remoteAccess.setSharingMode", mode: "allExceptExcluded" });
      expect(all.checked).toBe(true);
      expect(container.textContent).toContain("remoteAccess.newProjectsShared");

      const label = [...container.querySelectorAll("label")]
        .find(item => item.textContent?.trim() === "remoteAccess.shareCommandDetails")!;
      const commandDetails = label.querySelector<HTMLInputElement>('input[role="switch"]')!;
      expect(commandDetails.checked).toBe(false);
      await act(async () => commandDetails.click());

      expect(request).toHaveBeenCalledWith({ type: "remoteAccess.setCommandDetailsSharing", enabled: true });
      expect(commandDetails.checked).toBe(true);
    } finally {
      await act(async () => renderer.unmount());
      container.remove();
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });
});

/** Finds a control by its translated label in the isolated settings panel. */
function findButton(container: HTMLElement, label: string): HTMLButtonElement | undefined {
  return Array.from(container.querySelectorAll("button")).find(button => button.textContent === label);
}
