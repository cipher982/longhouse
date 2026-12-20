import { describe, expect, it } from "vitest";
import type { AgentSessionProjectionItem } from "@/shared/api/agents";
import type { TimelineItem } from "@/shared/session/model";
import { mergeProjectionPages } from "@/shared/api/projectionInputs";
import { anchoredIndex, splitInputRows } from "../inputRows";

const event = (id: number, extra: object = {}): AgentSessionProjectionItem => ({
  kind: "event",
  session_id: "s",
  timestamp: "2026-12-16T10:00:00Z",
  event: {
    id,
    cursor: `c-${id}`,
    role: "assistant",
    content_text: `row ${id}`,
    tool_input_json: null,
    tool_output_text: null,
    tool_call_id: null,
    timestamp: "2026-12-16T10:00:00Z",
    ...extra,
  },
});

const input = (clientRequestId: string, placement: "anchored" | "tail"): AgentSessionProjectionItem => ({
  kind: "input",
  session_id: "s",
  timestamp: "2026-12-16T10:00:00Z",
  placement,
  input: { client_request_id: clientRequestId, text: clientRequestId, intent: "auto", status: "delivered" },
});

const message = (id: number | string): TimelineItem => ({
  kind: "message",
  event: {
    id,
    role: "assistant",
    content_text: `row ${id}`,
    tool_name: null,
    tool_input_json: null,
    tool_output_text: null,
    tool_call_id: null,
    timestamp: "2026-12-16T10:00:00Z",
  },
});

describe("splitInputRows", () => {
  it("takes input rows out of the transcript rows, each after the row the server put it after", () => {
    const split = splitInputRows([input("first", "anchored"), event(1), event(2), input("mid", "anchored"), event(3), input("waits", "tail")]);
    expect(split.items.map((item) => item.event?.id)).toEqual([1, 2, 3]);
    expect(split.inputRows.map((row) => [row.input.client_request_id, row.placement, row.after])).toEqual([
      ["first", "anchored", -1],
      ["mid", "anchored", 1],
      ["waits", "tail", 2],
    ]);
    expect([...split.order]).toEqual([["1", 0], ["2", 1], ["3", 2]]);
  });

  it("updates overlapping events in place but takes a moved input at its new position", () => {
    const finished = event(1, { tool_output_text: "done" });
    const pages = [
      { items: [event(1), input("move", "tail"), event(2)] },
      { items: [finished, input("move", "anchored"), event(3)] },
    ];
    const split = splitInputRows(mergeProjectionPages(pages));
    expect(split.items).toEqual([finished, event(2), event(3)]);
    expect(split.inputRows).toMatchObject([{ input: { client_request_id: "move" }, placement: "anchored", after: 1 }]);
    expect(pages[0].items[0]).toEqual(event(1));
  });

  it("drops an input whose transcript row the pages hold", () => {
    const echo = event(4, { role: "user", input_origin: { authored_via: "longhouse", client_request_id: "sent" } });
    const split = splitInputRows([event(1), input("sent", "anchored"), event(2), echo]);
    expect(split.inputRows).toEqual([]);
    expect(split.items.map((item) => item.event?.id)).toEqual([1, 2, 4]);
  });
});

describe("anchoredIndex", () => {
  const order = new Map([["1", 0], ["2", 1], ["3", 2]]);
  it("stands an input before the first drawn row the server put after it", () => {
    const items = [message(1), message(2), message(3), message("live")];
    expect(anchoredIndex(-1, items, 3, order)).toBe(0);
    expect(anchoredIndex(0, items, 3, order)).toBe(1);
    // A filter hid row 2: the input still stands before row 3.
    expect(anchoredIndex(0, [message(1), message(3)], 2, order)).toBe(1);
    // After the last saved row: where the live rows start.
    expect(anchoredIndex(2, items, 3, order)).toBe(3);
  });
});
