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
  extra: Partial<Parameters<typeof buildOutboxEntries>[0]> = {},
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
    machineName: "cinder",
    ...extra,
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
      waiting_for_machine: true,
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

  it("anchors a running Console turn's send at the turn start, not the tail", () => {
    const active = receipt({
      status: "delivered",
      delivery_status: "delivered",
      created_at: "2026-12-16T04:35:53Z",
      turn: { turn_id: "turn-1", state: "active", is_fresh: true },
    });
    const [placed] = build([active]);
    expect(placed).toMatchObject({
      at: "2026-12-16T04:35:53Z",
      state: "delivered",
    });
    expect(placed.transcriptAnchor).toBe(false);

    // A send queued behind an earlier Console turn belongs where that turn
    // actually began, after the earlier turn's saved rows.
    const [queuedThenStarted] = build([
      receipt({
        status: "delivered",
        delivery_status: "delivered",
        created_at: "2026-12-16T04:35:53Z",
        turn: {
          turn_id: "turn-1",
          state: "active",
          started_at: "2026-12-16T04:40:00Z",
          is_fresh: true,
        },
      }),
    ]);
    expect(queuedThenStarted.at).toBe("2026-12-16T04:40:00Z");
    expect(queuedThenStarted.transcriptAnchor).toBe(false);

    // The executing machine's clock is the one transcript rows carry: a
    // receipt stamped 20s ahead on the server must not move the send under
    // the reply the turn already wrote.
    const [skewed] = build([
      receipt({
        status: "delivered",
        delivery_status: "delivered",
        created_at: "2026-12-16T04:36:10Z",
        turn: {
          turn_id: "turn-1",
          state: "active",
          started_at: "2026-12-16T04:36:10Z",
          transcript_started_at: "2026-12-16T04:35:53Z",
          is_fresh: true,
        },
      }),
    ]);
    expect(skewed.at).toBe("2026-12-16T04:35:53Z");
    expect(skewed.transcriptAnchor).toBe(true);

    // A steer waiting for its own row keeps its place at the tail.
    const [steer] = build([
      receipt({
        intent: "steer",
        status: "delivering",
        created_at: "2026-12-16T04:35:53Z",
        turn: { turn_id: "turn-1", state: "active", is_fresh: true },
      }),
    ]);
    expect(steer.state).toBe("steering");
    expect(steer.at).toBeUndefined();

    const [queued] = build([
      receipt({
        status: "delivering",
        created_at: "2026-12-16T04:35:53Z",
        turn: { turn_id: "turn-1", state: "queued", is_fresh: true },
      }),
    ]);
    expect(queued.at).toBeUndefined();
  });

  it("anchors this page's own active Console send at its receipt time", () => {
    const active = receipt({
      status: "delivered",
      delivery_status: "delivered",
      created_at: "2026-12-16T04:35:53Z",
      turn: { turn_id: "turn-1", state: "active", is_fresh: true },
    });
    const [own] = build(
      [active],
      [pendingSend({ phase: "active", sentAt: "2026-12-16T04:35:55Z" })],
    );
    expect(own).toMatchObject({
      state: "delivered",
      at: "2026-12-16T04:35:53Z",
    });
  });

  it("keeps the turn-start anchor as this page's own send settles", () => {
    const [settledPending] = build(
      [
        receipt({
          status: "delivered",
          delivery_status: "delivered",
          created_at: "2026-12-16T04:30:00Z",
          turn: {
            turn_id: "turn-1",
            state: "completed",
            started_at: "2026-12-16T04:40:00Z",
            is_fresh: true,
          },
        }),
      ],
      [pendingSend({ phase: "delivered", sentAt: "2026-12-16T04:30:01Z" })],
    );
    expect(settledPending).toMatchObject({
      state: "delivered",
      at: "2026-12-16T04:40:00Z",
    });
  });

  it("stands a wake where its turn began, not under that turn's reply", () => {
    // The 2026-12-16 case: a scheduled wake-up at 21:04 whose turn ended at
    // 21:06 drew under the turn's final answer.
    const [wake] = build([
      receipt({
        client_request_id: "wake:fd42ba2a:1",
        origin: "wake",
        text: "Scheduled wake-up",
        status: "delivered",
        created_at: "2026-12-16T21:04:00.385Z",
        turn: { turn_id: "turn-w", state: "completed", origin: "wake", is_fresh: false },
      }),
    ]);
    expect(wake).toMatchObject({
      origin: "wake",
      state: "delivered",
      at: "2026-12-16T21:04:00.385Z",
    });
    const [anchored] = build([
      receipt({
        client_request_id: "wake:fd42ba2a:2",
        origin: "wake",
        status: "delivered",
        created_at: "2026-12-16T21:04:00.385Z",
        turn: {
          turn_id: "turn-w",
          state: "active",
          origin: "wake",
          transcript_started_at: "2026-12-16T21:04:00.251Z",
          is_fresh: true,
        },
      }),
    ]);
    expect(anchored).toMatchObject({ at: "2026-12-16T21:04:00.251Z", transcriptAnchor: true });
  });

  it("anchors a stale delivered Console send instead of dropping it to the tail", () => {
    const [stale] = build([
      receipt({
        status: "delivered",
        delivery_status: "delivered",
        created_at: "2026-12-16T04:35:53Z",
        turn: {
          turn_id: "turn-1",
          state: "active",
          started_at: "2026-12-16T04:35:53Z",
          is_fresh: false,
        },
      }),
    ]);
    expect(stale).toMatchObject({
      state: "delivered",
      at: "2026-12-16T04:35:53Z",
    });
  });

  it("keeps the turn-start anchor after a queued Console turn settles", () => {
    const [settled] = build(
      [
        receipt({
          status: "delivered",
          delivery_status: "delivered",
          created_at: "2026-12-16T04:30:00Z",
          turn: {
            turn_id: "turn-1",
            state: "completed",
            started_at: "2026-12-16T04:40:00Z",
            is_fresh: true,
          },
        }),
      ],
      [],
      {
        loaded: {
          eventIds: new Set(),
          requestIds: new Set(),
          newestMs: Date.parse("2026-12-16T04:45:00Z"),
          newestUserMs: Number.NaN,
        },
      },
    );
    expect(settled.at).toBe("2026-12-16T04:40:00Z");
  });
});
