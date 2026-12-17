import { describe, expect, it } from "vitest";
import type { QueuedInputSummary } from "@/shared/api/sessionChat";
import type { TimelineItem } from "@/shared/session/model";
import { failedBeforeRecorded, isSettledDelivery, loadedSends, transcriptShowsSend } from "../unrecordedInputs";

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

  it("reads the request ids the server stamped on loaded head-branch user rows, never their words", () => {
    const stamped = { input_origin: { authored_via: "longhouse", client_request_id: "web-1" } };
    const echoed = loadedSends([
      userRow("evt-1", "yes", "2026-12-08T14:43:21Z", stamped),
      userRow("evt-2", "keep going", "2026-12-08T14:43:22Z"),
      userRow("evt-3", "old", "2026-12-08T14:43:23Z", {
        input_origin: { authored_via: "longhouse", client_request_id: "web-abandoned" },
        is_head_branch: false,
      }),
    ]).requestIds;
    expect([...echoed]).toEqual(["web-1"]);
    expect(loadedSends(undefined).requestIds.size).toBe(0);
  });

  it("shows a send by its linked row once that row is loaded", () => {
    const loaded = loadedSends([userRow("evt-1", "yes", "2026-12-08T14:43:21Z")]);
    expect(transcriptShowsSend(receipt({ durable_event_id: "evt-1" }), loaded)).toBe(true);
    expect(transcriptShowsSend(receipt({ durable_event_id: "evt-2", event_at: "2026-12-08T14:43:30Z" }), loaded)).toBe(false);
  });

  it("shows a send by a loaded row the server stamped with its request id, never by its words", () => {
    const loaded = loadedSends([
      userRow("evt-1", "yes", "2026-12-08T14:43:21Z", { input_origin: { authored_via: "longhouse", client_request_id: "web-1" } }),
      userRow("typed", "keep going", "2026-12-08T14:43:22Z"),
    ]);
    expect(transcriptShowsSend(receipt({ client_request_id: "web-1" }), loaded)).toBe(true);
    expect(transcriptShowsSend(receipt({ client_request_id: "web-2" }), loaded)).toBe(false);
  });

  it("treats a linked event no newer than the page as shown, and a newer one as not read yet", () => {
    // The reply was saved at 14:43:20; Claude read the steer sent at 14:43:18
    // only at 14:43:21, so this page has not read its row yet.
    const loaded = loadedSends([
      userRow("evt-0", "start", "2026-12-08T14:40:00Z"),
      { kind: "message", event: { ...(userRow("r", "", "2026-12-08T14:43:20Z") as { event: object }).event, role: "assistant" } } as TimelineItem,
    ]);
    const steer = receipt({ durable_event_id: "evt-1", created_at: "2026-12-08T14:43:18Z", event_at: "2026-12-08T14:43:21Z" });
    expect(transcriptShowsSend(steer, loaded)).toBe(false);
    // An older page holds it, or the page draws it as something else.
    const older = receipt({ durable_event_id: "evt-2", created_at: "2026-12-08T14:00:00Z", event_at: "2026-12-08T14:00:01Z" });
    expect(transcriptShowsSend(older, loaded)).toBe(true);
    // A receipt linked before event times were recorded is judged by its send time.
    expect(transcriptShowsSend(receipt({ durable_event_id: "evt-3", created_at: "2026-12-08T14:43:25Z" }), loaded)).toBe(false);
  });

  it("shows nothing before the transcript has loaded", () => {
    const loaded = loadedSends([]);
    expect(transcriptShowsSend(receipt({ durable_event_id: "evt-1", event_at: "2026-12-08T14:43:21Z" }), loaded)).toBe(false);
  });
});
