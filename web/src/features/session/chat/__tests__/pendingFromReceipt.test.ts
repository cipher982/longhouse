import { describe, expect, it } from "vitest";
import type { QueuedInputSummary } from "@/shared/api/index";
import { pendingFromReceipt } from "../inputOutboxStorage";

function served(
  delivery: QueuedInputSummary["delivery"],
  extra: Partial<QueuedInputSummary> = {},
): QueuedInputSummary {
  return { text: "hi", intent: "auto", status: "delivering", delivery, ...extra };
}

describe("pendingFromReceipt", () => {
  it("maps each delivery to the phase this page's send takes", () => {
    expect(pendingFromReceipt(served("queued")).phase).toBe("queued");
    expect(pendingFromReceipt(served("sending")).phase).toBeNull();
    expect(pendingFromReceipt(served("waiting_for_machine")).phase).toBeNull();
    expect(pendingFromReceipt(served("delivered", { status: "delivered" })).phase).toBe("delivered");
    expect(pendingFromReceipt(served("unconfirmed", { status: "failed" })).phase).toBe("unknown");
    expect(pendingFromReceipt(served("failed", { status: "failed" })).phase).toBe("failed");
    expect(pendingFromReceipt(served("cancelled", { status: "cancelled" }))).toMatchObject({
      phase: "failed",
      detail: "Input was cancelled before completion.",
    });
  });

  it("keeps a running Console turn's phase so it is read until the turn ends", () => {
    const turn = { turn_id: "t", state: "starting", is_fresh: true } as QueuedInputSummary["turn"];
    expect(pendingFromReceipt(served("starting", { turn })).phase).toBe("starting");
    expect(pendingFromReceipt(served("sending", { turn })).phase).toBe("starting");
    const active = { turn_id: "t", state: "active", is_fresh: true } as QueuedInputSummary["turn"];
    expect(pendingFromReceipt(served("delivered", { status: "delivered", turn: active })).phase).toBe("active");
    // Once the transcript links it, the turn no longer matters.
    expect(
      pendingFromReceipt(served("delivered", { status: "delivered", turn: active, durable_event_id: "e1" })).phase,
    ).toBe("delivered");
  });

  it("says a stale turn has no signal, and reads an absent delivery as sending", () => {
    expect(pendingFromReceipt(served("stale"))).toMatchObject({
      phase: "unknown",
      detail: "no recent signal from its machine, so its status is unknown",
    });
    expect(pendingFromReceipt(served(undefined)).phase).toBeNull();
  });
});
