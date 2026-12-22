import { describe, expect, it } from "vitest";
import {
  OUTBOX_RECEIPT_MARK,
  OUTBOX_STATE_LABEL,
  receiptOutboxState,
  type OutboxEntryState,
} from "../OutboxRow";

describe("receiptOutboxState", () => {
  const label = (intent: string, status: string, steerAwaitingEcho = true) => {
    const state = receiptOutboxState(intent, status, steerAwaitingEcho);
    return state ? OUTBOX_STATE_LABEL[state] : null;
  };

  it("says a waiting follow-up follows up, and any other waiting input waits", () => {
    expect(label("follow_up", "queued")).toBe("Follows up after this turn");
    expect(label("auto", "queued")).toBe("Waiting to send");
    expect(label("steer", "queued")).toBe("Waiting to send");
  });

  it("says a steer waits for the agent until its transcript echo exists", () => {
    expect(label("steer", "delivering")).toBe("Waiting for agent");
    expect(label("steer", "delivered")).toBe("Waiting for agent");
    expect(receiptOutboxState("steer", "delivered", false)).toBe("delivered");
  });

  it("marks a delivering input saved and a delivered one delivered, with no words", () => {
    expect(receiptOutboxState("auto", "delivered", true)).toBe("delivered");
    expect(receiptOutboxState("follow_up", "delivered", true)).toBe("delivered");
    expect(receiptOutboxState("auto", "delivering", true)).toBe("saved");
    expect(receiptOutboxState("follow_up", "delivering", true)).toBe("saved");
    expect(label("auto", "delivered")).toBe("");
    expect(label("auto", "delivering")).toBe("");
  });

  it("leaves terminal statuses to the failure paths", () => {
    expect(receiptOutboxState("auto", "failed", true)).toBeNull();
    expect(receiptOutboxState("auto", "cancelled", true)).toBeNull();
  });

  it("draws a clock while sending, one tick once saved, two once delivered", () => {
    const mark = (state: OutboxEntryState) => OUTBOX_RECEIPT_MARK[state];
    expect(mark("sending")).toBe("sending");
    for (const state of ["saved", "follow-up", "waiting", "steering", "unread", "offline", "unconfirmed"] as const) {
      expect(mark(state)).toBe("saved");
    }
    expect(mark("delivered")).toBe("delivered");
    expect(mark("failed")).toBe("failed");
  });

  it("uses words only for the exceptions", () => {
    expect(OUTBOX_STATE_LABEL.sending).toBe("");
    expect(OUTBOX_STATE_LABEL.saved).toBe("");
    expect(OUTBOX_STATE_LABEL.delivered).toBe("");
    expect(OUTBOX_STATE_LABEL.offline).toBe("Waiting for your machine");
    expect(OUTBOX_STATE_LABEL.failed).toBe("Not delivered");
  });

  it("never says queue in a label", () => {
    for (const text of Object.values(OUTBOX_STATE_LABEL)) {
      expect(text).not.toMatch(/queue/i);
    }
  });
});
