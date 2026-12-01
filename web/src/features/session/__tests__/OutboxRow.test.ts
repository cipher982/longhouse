import { describe, expect, it } from "vitest";
import { OUTBOX_STATE_LABEL, receiptOutboxState } from "../OutboxRow";

describe("receiptOutboxState", () => {
  const label = (intent: string, status: string, steerPointAhead = true) => {
    const state = receiptOutboxState(intent, status, steerPointAhead);
    return state ? OUTBOX_STATE_LABEL[state] : null;
  };

  it("says a waiting follow-up follows up, and any other waiting input waits", () => {
    expect(label("follow_up", "queued")).toBe("Follows up after this turn");
    expect(label("auto", "queued")).toBe("Waiting to send");
    expect(label("steer", "queued")).toBe("Waiting to send");
  });

  it("says a steer is steering while it is delivering or its turn still runs", () => {
    expect(label("steer", "delivering")).toBe("Steering at next step");
    expect(label("steer", "delivered")).toBe("Steering at next step");
    expect(label("steer", "delivered", false)).toBe("Delivered");
  });

  it("says other delivered inputs are Delivered and delivering ones are Sending", () => {
    expect(label("auto", "delivered")).toBe("Delivered");
    expect(label("follow_up", "delivered")).toBe("Delivered");
    expect(label("auto", "delivering")).toBe("Sending…");
    expect(label("follow_up", "delivering")).toBe("Sending…");
  });

  it("leaves terminal statuses to the failure paths", () => {
    expect(receiptOutboxState("auto", "failed", true)).toBeNull();
    expect(receiptOutboxState("auto", "cancelled", true)).toBeNull();
  });

  it("never says queue in a label", () => {
    for (const text of Object.values(OUTBOX_STATE_LABEL)) {
      expect(text).not.toMatch(/queue/i);
    }
  });
});
