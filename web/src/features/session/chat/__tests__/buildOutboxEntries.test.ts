import { describe, expect, it } from "vitest";
import type { QueuedInputSummary } from "@/shared/api/index";
import { buildOutboxEntries, type OutboxActionHandlers } from "../buildOutboxEntries";
import type { PendingManagedLocalInput } from "../inputOutboxStorage";
import { withDelivery } from "@/shared/test/serverDelivery";
import type { InputRow } from "@/shared/session/model/inputRows";

function tail(input: QueuedInputSummary): InputRow {
  return { input, placement: "tail", after: 3 };
}

function anchored(input: QueuedInputSummary, after: number): InputRow {
  return { input, placement: "anchored", after };
}

function build(
  rows: Array<QueuedInputSummary | InputRow>,
  pending: PendingManagedLocalInput[] = [],
  extra: Partial<Parameters<typeof buildOutboxEntries>[0]> = {},
) {
  return buildOutboxEntries({
    sessionId: "sess-receipt-marks",
    ownsManagedInputs: true,
    isManagedLocal: true,
    isComposerDisabled: false,
    isSubmitting: false,
    echoed: new Set<string>(),
    inputRows: rows.map((row) => ("input" in row ? row : tail(row))),
    pendingManagedLocalInputs: pending,
    outboxActionsRef: { current: {} as OutboxActionHandlers },
    machineName: "cinder",
    ...extra,
  });
}

function receipt(overrides: Partial<QueuedInputSummary>): QueuedInputSummary {
  // The fixture states the facts; `withDelivery` fills what the server adds.
  return withDelivery({
    id: 1,
    client_request_id: "crid-1",
    text: "fix the login test",
    intent: "auto",
    status: "delivering",
    created_at: new Date().toISOString(),
    turn: { turn_id: "turn-1", state: "starting", is_fresh: true },
    ...overrides,
  });
}

function pendingSend(overrides: Partial<PendingManagedLocalInput>): PendingManagedLocalInput {
  return {
    text: "fix the login test",
    clientRequestId: "crid-1",
    sentAt: new Date().toISOString(),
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

  it("says whether the agent read a steer, not only that the provider has it", () => {
    const steer = (over: Partial<QueuedInputSummary>) =>
      build([receipt({ intent: "steer", status: "delivered", turn: null, ...over })])[0];
    expect(steer({ delivery: "waiting_for_agent" }).state).toBe("steering");
    expect(steer({ delivery: "unread" }).state).toBe("unread");
    // A command the provider answered.
    expect(steer({ delivery: "delivered" }).state).toBe("delivered");
  });

  it("stands each input where the server put it, in the server's order", () => {
    const first = receipt({
      client_request_id: "remote-1",
      status: "delivered",
      turn: { turn_id: "turn-1", state: "active", is_fresh: true },
    });
    const second = receipt({ id: 2, client_request_id: "remote-2", status: "delivered", turn: null });
    const waiting = receipt({ id: 3, client_request_id: "remote-3", status: "queued", intent: "follow_up", turn: null });
    const entries = build([anchored(first, 4), anchored(second, 9), tail(waiting)]);
    expect(entries.map((entry) => [entry.clientRequestId, entry.placement, entry.after])).toEqual([
      ["remote-1", "anchored", 4],
      ["remote-2", "anchored", 9],
      ["remote-3", "tail", 3],
    ]);
    expect(entries.map((entry) => entry.state)).toEqual(["delivered", "delivered", "follow-up"]);
  });

  it("gives this page's own send the place of its server row, and the tail until there is one", () => {
    const active = receipt({
      status: "delivered",
      delivery_status: "delivered",
      turn: { turn_id: "turn-1", state: "active", is_fresh: true },
    });
    const [own] = build([anchored(active, 7)], [pendingSend({ phase: "active" })]);
    expect(own).toMatchObject({ key: "pending:crid-1", state: "delivered", placement: "anchored", after: 7 });

    const [early] = build([], [pendingSend({ phase: "active" })], {
      exactReceipts: new Map([["crid-1", active]]),
    });
    expect(early).toMatchObject({ key: "pending:crid-1", state: "delivered" });
    expect(early.placement).toBeUndefined();
  });

  it("stands a wake where the server put it, as a wake", () => {
    const [wake] = build([
      anchored(
        receipt({
          client_request_id: "wake:fd42ba2a:1",
          origin: "wake",
          text: "Scheduled wake-up",
          status: "delivered",
          turn: { turn_id: "turn-w", state: "completed", origin: "wake", is_fresh: false },
        }),
        12,
      ),
    ]);
    expect(wake).toMatchObject({ origin: "wake", state: "delivered", placement: "anchored", after: 12 });
  });

  it("leaves an input to its transcript row once the loaded rows carry its request id", () => {
    const delivered = receipt({ status: "delivered", turn: null });
    expect(build([anchored(delivered, 2)], [], { echoed: new Set(["crid-1"]) })).toEqual([]);
  });

  it("shows the provider's answer a receipt keeps, for a send this page did not deliver", () => {
    const answer = { name: "goal", ran: true, turn_started: false };
    const delivered = receipt({ text: "/goal clear", status: "delivered", turn: null, command: answer });
    // Delivered by the queue or another client: only the receipt knows.
    expect(build([delivered])[0]).toMatchObject({ state: "delivered", commandReply: answer });
    // This page's own send that the queue delivered after the POST returned.
    const [own] = build([delivered], [pendingSend({ text: "/goal clear", phase: "delivered" })]);
    expect(own.commandReply).toEqual(answer);
  });

  it("says a delivered send whose run failed before it was recorded never reached the agent", () => {
    const [lost] = build([
      anchored(receipt({ status: "delivered", turn: { turn_id: "turn-1", state: "failed", is_fresh: true } }), 2),
    ]);
    expect(lost).toMatchObject({ state: "failed", detail: "the run ended before the agent read it", placement: "anchored" });
    expect(lost.actions?.map((action) => action.label)).toEqual(["Discard"]);
  });
});

describe("buildOutboxEntries reads the server's delivery", () => {
  // Facts that would point the old derivation elsewhere: only `delivery` decides.
  const served = (delivery: NonNullable<QueuedInputSummary["delivery"]>, extra: Partial<QueuedInputSummary> = {}) =>
    ({
      id: 1,
      client_request_id: "crid-1",
      text: "fix the login test",
      intent: "auto",
      status: "delivering",
      delivery,
      created_at: new Date().toISOString(),
      ...extra,
    }) as QueuedInputSummary;

  it("draws queued as waiting, or following up, with Cancel, after the in-flight rows", () => {
    const [waiting] = build([served("queued")]);
    expect(waiting).toMatchObject({ state: "waiting" });
    expect(waiting.actions?.map((action) => action.label)).toEqual(["Cancel"]);
    expect(build([served("queued", { intent: "follow_up" })])[0].state).toBe("follow-up");
  });

  it("draws waiting_for_machine as offline with the machine's name", () => {
    expect(build([served("waiting_for_machine")])[0]).toMatchObject({
      state: "offline",
      label: "Waiting for cinder",
      detail: null,
    });
  });

  it("draws sending as saved, and a steer as steering", () => {
    expect(build([served("sending")])[0]).toMatchObject({ state: "saved", detail: null });
    expect(build([served("sending", { intent: "steer" })])[0].state).toBe("steering");
  });

  it("marks starting only for a message the provider does not hold yet", () => {
    expect(build([served("starting")])[0]).toMatchObject({ state: "saved", starting: true });
    expect(build([served("sending")])[0].starting).toBe(false);
  });

  it("draws delivered as Delivered", () => {
    expect(build([served("delivered", { status: "delivered" })])[0]).toMatchObject({ state: "delivered", detail: null });
  });

  it("says a stale turn has no recent signal, delivered or not, with nothing to press", () => {
    const noSignal = "no recent signal from its machine, so its status is unknown";
    const [undelivered] = build([served("stale")]);
    expect(undelivered).toMatchObject({ state: "saved", detail: noSignal });
    expect(undelivered.actions).toBeUndefined();
    expect(build([served("stale", { status: "delivered" })])[0]).toMatchObject({
      state: "delivered",
      detail: noSignal,
    });
  });

  it("draws unconfirmed as No answer with Hide, never Retry", () => {
    const [entry] = build([served("unconfirmed", { status: "failed" })]);
    expect(entry).toMatchObject({ state: "unconfirmed", detail: "it may still reach the agent" });
    expect(entry.actions?.map((action) => action.label)).toEqual(["Copy", "Hide"]);
  });

  it("draws failed with the server's sentence, and a failure after delivery with Discard only", () => {
    const [failed] = build([
      served("failed", { status: "failed", last_error_message: "Codex could not process this message." }),
    ]);
    expect(failed).toMatchObject({ state: "failed", detail: "Codex could not process this message." });
    const [lost] = build([served("failed", { status: "delivered" })]);
    expect(lost).toMatchObject({ state: "failed", detail: "the run ended before the agent read it" });
    expect(lost.actions?.map((action) => action.label)).toEqual(["Discard"]);
  });

  it("draws a cancelled receipt with no error as nothing", () => {
    expect(build([served("cancelled", { status: "cancelled" })])).toEqual([]);
  });

  it("reads a receipt with no delivery (an older server) as sending", () => {
    const old = served("delivered", { status: "delivered" });
    delete old.delivery;
    expect(build([old])[0]).toMatchObject({ state: "saved" });
  });

  it("draws this page's own send from its receipt's delivery", () => {
    const pendingUnconfirmed = build(
      [served("unconfirmed", { status: "failed" })],
      [pendingSend({ phase: "unknown" })],
    );
    expect(pendingUnconfirmed[0]).toMatchObject({ state: "unconfirmed" });
    expect(
      build([served("stale")], [pendingSend({ phase: "unknown" })])[0],
    ).toMatchObject({ state: "saved", detail: expect.stringContaining("no recent signal") });
    expect(
      build([served("waiting_for_machine")], [pendingSend({ phase: "starting" })])[0],
    ).toMatchObject({ state: "offline" });
    expect(
      build([served("queued")], [pendingSend({ phase: "queued" })])[0].state,
    ).toBe("waiting");
  });
});

describe("a steer to a provider that reads it only when its reply ends", () => {
  const held = { open_calls: ["c1"], retry: null, unread_inputs: 1, steer_point: "reply_end" as const, can_deliver_now: true };
  const steer = receipt({ intent: "steer", status: "delivered", delivery: "waiting_for_agent", turn: null });

  it("says when it is read and offers to send it now", () => {
    let sent = 0;
    const handlers = { current: { deliverNow: async () => void (sent += 1) } as OutboxActionHandlers };
    const [entry] = build([steer], [], { liveWork: held, outboxActionsRef: handlers });
    expect(entry).toMatchObject({ state: "steering", label: "Will be read when this reply ends" });
    expect(entry.actions?.map((action) => action.label)).toEqual(["Stop and send now"]);
    entry.actions?.[0].onClick();
    expect(sent).toBe(1);
  });

  it("does the same for this page's own send", () => {
    const pending = pendingSend({ intent: "steer", phase: "delivered" });
    const [entry] = build([steer], [pending], { liveWork: held });
    expect(entry).toMatchObject({ state: "steering", label: "Will be read when this reply ends" });
    expect(entry.actions).toHaveLength(1);
  });

  it("offers nothing while the message is on its way, or when the agent reads it at the next step", () => {
    const sending = receipt({ intent: "steer", status: "delivering", delivery: "sending", turn: null });
    expect(build([sending], [], { liveWork: held })[0].actions).toBeUndefined();
    const step = { ...held, steer_point: "step" as const, can_deliver_now: false };
    const [entry] = build([steer], [], { liveWork: step });
    expect(entry.label).toBeNull();
    expect(entry.actions).toBeUndefined();
  });
});
