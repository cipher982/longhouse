import { describe, expect, it } from "vitest";
import type { QueuedInputSummary } from "@/shared/api/sessionChat";
import type { TimelineItem } from "@/shared/session/model";
import {
  failedBeforeRecorded,
  isSettledDelivery,
  loadedTranscript,
  sentBeforeNewestRow,
  steerAwaitingRow,
  transcriptShowsSend,
} from "../unrecordedInputs";

function receipt(overrides: Partial<QueuedInputSummary>): QueuedInputSummary {
  return {
    text: "keep going",
    intent: "auto",
    status: "delivered",
    created_at: "2026-10-07T13:17:33Z",
    ...overrides,
  };
}

function userRow(id: string, text: string, timestamp: string, extra: object = {}): TimelineItem {
  return {
    kind: "message",
    event: {
      id,
      role: "user",
      content_text: text,
      tool_name: null,
      tool_input_json: null,
      tool_output_text: null,
      tool_call_id: null,
      timestamp,
      in_active_context: true,
      ...extra,
    },
  };
}

describe("unrecorded inputs", () => {
  it("settles a delivered receipt once no Console turn runs on it", () => {
    expect(isSettledDelivery(receipt({}))).toBe(true);
    expect(isSettledDelivery(receipt({ turn: { turn_id: "t", state: "active" } as never }))).toBe(false);
    expect(isSettledDelivery(receipt({ turn: { turn_id: "t", state: "completed" } as never }))).toBe(true);
    expect(isSettledDelivery(receipt({ status: "queued" }))).toBe(false);
    expect(failedBeforeRecorded(receipt({ turn: { turn_id: "t", state: "failed" } as never }))).toBe(true);
  });

  it("shows a send by its linked row once that row is loaded", () => {
    const loaded = loadedTranscript([userRow("evt-1", "yes", "2026-12-08T14:43:21Z")]);
    expect(transcriptShowsSend(receipt({ durable_event_id: "evt-1" }), loaded)).toBe(true);
    expect(transcriptShowsSend(receipt({ durable_event_id: "evt-2", event_at: "2026-12-08T14:43:30Z" }), loaded)).toBe(false);
  });

  it("shows a send by a loaded row the server stamped with its request id", () => {
    const loaded = loadedTranscript([
      userRow("evt-1", "yes", "2026-12-08T14:43:21Z", { input_origin: { authored_via: "longhouse", client_request_id: "web-1" } }),
    ]);
    expect(transcriptShowsSend(receipt({ client_request_id: "web-1" }), loaded)).toBe(true);
    expect(transcriptShowsSend(receipt({ client_request_id: "web-2" }), loaded)).toBe(false);
  });

  it("never shows a send by a row with the same words", () => {
    // A "yes" typed in the terminal is not the "yes" sent a moment later;
    // the server's linker decides, by id, never this page by text.
    const loaded = loadedTranscript([userRow("typed", "keep going", "2026-10-07T13:17:34Z")]);
    expect(transcriptShowsSend(receipt({ client_request_id: "web-1" }), loaded)).toBe(false);
  });

  it("treats a linked event no newer than the page as shown, and a newer one as not read yet", () => {
    // The reply was saved at 14:43:20; Claude read the steer sent at 14:43:18
    // only at 14:43:21, so this page has not read its row yet.
    const loaded = loadedTranscript([
      userRow("evt-0", "start", "2026-12-08T14:40:00Z"),
      { kind: "message", event: { ...(userRow("r", "", "2026-12-08T14:43:20Z") as { event: object }).event, role: "assistant" } } as TimelineItem,
    ]);
    const steer = receipt({ durable_event_id: "evt-1", created_at: "2026-12-08T14:43:18Z", event_at: "2026-12-08T14:43:21Z" });
    expect(transcriptShowsSend(steer, loaded)).toBe(false);
    // An older page holds it, or the page draws it as something else.
    const older = receipt({ durable_event_id: "evt-2", created_at: "2026-12-08T14:00:00Z", event_at: "2026-12-08T14:00:01Z" });
    expect(transcriptShowsSend(older, loaded)).toBe(true);
  });

  it("judges a receipt linked before event times were recorded by its send time", () => {
    const loaded = loadedTranscript([userRow("evt-9", "later", "2026-12-08T15:00:00Z")]);
    expect(transcriptShowsSend(receipt({ durable_event_id: "evt-1", created_at: "2026-12-08T14:00:00Z" }), loaded)).toBe(true);
    expect(transcriptShowsSend(receipt({ durable_event_id: "evt-1", created_at: "2026-12-08T15:00:05Z" }), loaded)).toBe(false);
  });

  it("shows nothing before the transcript has loaded", () => {
    const loaded = loadedTranscript([]);
    expect(transcriptShowsSend(receipt({ durable_event_id: "evt-1", event_at: "2026-12-08T14:43:21Z" }), loaded)).toBe(false);
  });
  it("calls a send placed by time only once the page has read past it", () => {
    const loaded = loadedTranscript([userRow("evt-9", "later", "2026-12-08T15:00:00Z")]);
    expect(sentBeforeNewestRow(receipt({ created_at: "2026-12-08T14:59:00Z" }), loaded)).toBe(true);
    expect(sentBeforeNewestRow(receipt({ created_at: "2026-12-08T15:00:05Z" }), loaded)).toBe(false);
    expect(sentBeforeNewestRow(receipt({ created_at: "2026-12-08T14:59:00Z" }), loadedTranscript([]))).toBe(false);
  });

  it("keeps a delivered steer with no row at the bottom while the turn it was sent into runs", () => {
    // Sent 14:43:18 while Claude wrote its reply (saved 14:43:20); Claude
    // reads it at its Stop hook and writes its row after the reply.
    const reply = { ...userRow("reply", "done", "2026-12-08T14:43:20Z"), event: { ...userRow("reply", "done", "2026-12-08T14:43:20Z").event, role: "assistant" } } as TimelineItem;
    const loaded = loadedTranscript([userRow("turn", "start", "2026-12-08T14:40:00Z"), reply]);
    const steer = receipt({ intent: "steer", created_at: "2026-12-08T14:43:18Z" });
    expect(sentBeforeNewestRow(steer, loaded)).toBe(true);
    expect(steerAwaitingRow(steer, loaded, true)).toBe(true);
    // The session stopped: the steer stands at its send time.
    expect(steerAwaitingRow(steer, loaded, false)).toBe(false);
    // A newer user row started another turn: the steer's turn is over.
    const later = loadedTranscript([userRow("turn", "start", "2026-12-08T14:40:00Z"), reply, userRow("next", "next", "2026-12-08T14:50:00Z")]);
    expect(steerAwaitingRow(steer, later, true)).toBe(false);
    // Only steers, and only before they are linked.
    expect(steerAwaitingRow({ ...steer, intent: "auto" }, loaded, true)).toBe(false);
    expect(steerAwaitingRow({ ...steer, durable_event_id: "evt-1" }, loaded, true)).toBe(false);
  });
});
