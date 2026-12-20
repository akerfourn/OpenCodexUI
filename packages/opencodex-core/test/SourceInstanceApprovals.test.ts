import { describe, expect, it, vi } from "vitest";
import type { OpenCodexEvent, OpenCodexSettings } from "@open-codex-ui/opencodex-protocol";
import { ApprovalService } from "../src/backend/support/ApprovalService";

describe("source instance approval cleanup", () => {
  it("should send only the decision to the daemon that owns the permission request", () => {
    const events: OpenCodexEvent[] = [];
    const respond = vi.fn();
    const rejectServerRequest = vi.fn();
    const getClient = vi.fn(() => ({ respond, rejectServerRequest }) as never);
    const service = new ApprovalService({
      settings: { getSettings: () => ({ language: "en" } as OpenCodexSettings) },
      events: { emit: event => events.push(event) },
      clients: { getClient }
    });
    service.handleServerRequest({
      id: 1, method: "item/permissions/requestApproval",
      params: { permissions: { network: { enabled: false } } }, daemonApproval: true
    }, "b");
    const request = events.find(event => event.type === "approval.requested");
    if (request?.type !== "approval.requested") throw new Error("Missing permission request");

    service.resolveApproval(request.approval.id, "decline");

    expect(getClient).toHaveBeenCalledWith("b");
    expect(respond).toHaveBeenCalledWith(1, { opencodexDecision: "decline" });
    expect(rejectServerRequest).not.toHaveBeenCalled();
  });

  it("should reject an old UI approval ID when a restarted source reuses its handle", () => {
    const events: OpenCodexEvent[] = [];
    const respond = vi.fn();
    const service = new ApprovalService({
      settings: { getSettings: () => ({ language: "en" } as OpenCodexSettings) },
      events: { emit: event => events.push(event) },
      clients: { getClient: () => ({ respond }) as never }
    });
    const request = { id: "opencodex-approval:1", method: "item/commandExecution/requestApproval",
      daemonApproval: true } as const;
    service.handleServerRequest(request, "a");
    service.clearSource("a");
    service.handleServerRequest(request, "a");
    const [old, current] = events.filter(event => event.type === "approval.requested").map(event => event.approval);

    service.resolveApproval(old!.id, "accept");
    expect(respond).not.toHaveBeenCalled();

    service.handleServerNotification({
      method: "serverRequest/resolved", params: { requestId: request.id }
    }, "a");
    expect(events.at(-1)).toEqual({ type: "approval.resolved", approvalId: current!.id });
    service.resolveApproval(current!.id, "accept");
    expect(respond).not.toHaveBeenCalled();
  });

  it("should clear only the stopped source prompts even when native IDs are identical", () => {
    const events: OpenCodexEvent[] = [];
    const respond = vi.fn();
    const service = new ApprovalService({
      settings: { getSettings: () => ({ language: "en" } as OpenCodexSettings) },
      events: { emit: event => events.push(event) },
      clients: { getClient: () => ({ respond }) as never }
    });
    const request = { id: 1, method: "item/commandExecution/requestApproval", params: {} };
    service.handleServerRequest(request, "a");
    service.handleServerRequest(request, "b");
    const approvals = events.filter(event => event.type === "approval.requested").map(event => event.approval);
    expect(approvals[0]!.id).not.toBe(approvals[1]!.id);

    service.clearSource("a");
    service.clearSource("a");
    expect(events.filter(event => event.type === "approval.resolved")).toEqual([
      { type: "approval.resolved", approvalId: approvals[0]!.id }
    ]);
    expect(respond).not.toHaveBeenCalled();
    service.resolveApproval(approvals[1]!.id, "accept");
    expect(respond).toHaveBeenCalledWith(1, { decision: "accept" });
    service.resolveApproval(approvals[0]!.id, "accept");
    expect(respond).toHaveBeenCalledOnce();
    expect(events.at(-1)).toMatchObject({ type: "error" });
  });
});
