import { describe, expect, it } from "vitest";
import type { QueuedInputSummary } from "@/shared/api/index";
import { buildOutboxEntries, type OutboxActionHandlers } from "../buildOutboxEntries";
import type { PendingManagedLocalInput } from "../inputOutboxStorage";

const loaded = {
  eventIds: new Set<string>(),
  requestIds: new Set<string>(),
  newestMs: Number.NaN,
  newestUserMs: Number.NaN,
};

function build(
  receiptRows: QueuedInputSummary[],
  pending: PendingManagedLocalInput[] = [],
) {
  return buildOutboxEntries({
    sessionId: "sess-receipt-marks",
    ownsManagedInputs: true,
    isManagedLocal: true,
    isComposerDisabled: false,
    isSessionExecuting: false,
    isSubmitting: false,
    loaded,
    receiptRows,
    pendingManagedLocalInputs: pending,
    turnEndedDraft: null,
    outboxActionsRef: { current: {} as OutboxActionHandlers },
    onDismissTurnEndedDraft: () => {},
    hostLabel: "cinder",
  });
}

function receipt(overrides: Partial<QueuedInputSummary>): QueuedInputSummary {
  return {
    id: 1,
    client_request_id: "crid-1",
    text: "fix the login test",
    intent: "auto",
    status: "delivering",
    created_at: new Date().toISOString(),
    turn: { turn_id: "turn-1", state: "starting", is_fresh: true },
    ...overrides,
  };
}

function pendingSend(overrides: Partial<PendingManagedLocalInput>): PendingManagedLocalInput {
  return {
    text: "fix the login test",
    clientRequestId: "crid-1",
    sentAt: new Date().toISOString(),
    serverInputId: null,
    intent: "auto",
    attachments: [],
    phase: "submitting",
    ...overrides,
  };
}

describe("buildOutboxEntries receipt marks", () => {
  it("keeps the clock while the request is out, and ticks once Longhouse saved it", () => {
    expect(build([], [pendingSend({ phase: "submitting" })])[0]).toMatchObject({
      state: "sending",
    });
    const [saved] = build([receipt({})], [pendingSend({ phase: "starting" })]);
    expect(saved).toMatchObject({ state: "saved", starting: true });
  });

  it("says a message for an offline machine waits for that machine", () => {
    const offline = receipt({
      last_error_code: "machine_unreachable",
      last_error: "machine_offline: Waiting for the machine to connect",
      turn: { turn_id: "turn-1", state: "starting", is_fresh: false },
    });
    const [remote] = build([offline]);
    expect(remote).toMatchObject({ state: "offline", label: "Waiting for cinder", detail: null });
    expect(remote.starting).toBeFalsy();

    const [own] = build([offline], [pendingSend({ phase: "starting" })]);
    expect(own).toMatchObject({ state: "offline", label: "Waiting for cinder" });
    expect(own.starting).toBe(false);
  });

  it("marks a Console turn starting its provider until the provider holds the message", () => {
    const [launching] = build([
      receipt({ turn: { turn_id: "turn-1", state: "active", is_fresh: true } }),
    ]);
    expect(launching).toMatchObject({ state: "saved", starting: true });

    const [held] = build([
      receipt({
        status: "delivered",
        delivery_status: "delivered",
        turn: { turn_id: "turn-1", state: "active", is_fresh: true },
      }),
    ]);
    expect(held.state).toBe("delivered");
    expect(held.starting).toBeFalsy();
  });

  it("never marks a steer as starting a provider", () => {
    const [steer] = build([
      receipt({ intent: "steer", turn: { turn_id: "turn-1", state: "active", is_fresh: true } }),
    ]);
    expect(steer).toMatchObject({ state: "steering" });
    expect(steer.starting).toBe(false);
  });
});
