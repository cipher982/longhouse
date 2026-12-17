import { describe, expect, it } from "vitest";
import type { QueuedInputSummary } from "@/shared/api/sessionChat";
import type { TimelineItem } from "@/shared/session/model";
import { echoedRequestIds, failedBeforeRecorded, isSettledDelivery } from "../unrecordedInputs";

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
    const echoed = echoedRequestIds([
      userRow("evt-1", "yes", "2026-12-08T14:43:21Z", stamped),
      userRow("evt-2", "keep going", "2026-12-08T14:43:22Z"),
      userRow("evt-3", "old", "2026-12-08T14:43:23Z", {
        input_origin: { authored_via: "longhouse", client_request_id: "web-abandoned" },
        is_head_branch: false,
      }),
    ]);
    expect([...echoed]).toEqual(["web-1"]);
    expect(echoedRequestIds(undefined).size).toBe(0);
  });
});
