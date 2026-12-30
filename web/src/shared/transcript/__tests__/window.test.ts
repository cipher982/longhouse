import { describe, expect, it } from "vitest";
import type { AgentSessionProjectionItem } from "@/shared/api/agents";
import { applyAnswer, askFor, extendBy, FOLLOWED_ROWS, newestRows, type TranscriptAnswer, type TranscriptWindow } from "../window";

const item = (id: string, cursor: string | null = `c-${id}`, over = {}) =>
  ({ kind: "event", session_id: "s", timestamp: "t", event: { id, cursor, role: "assistant", ...over } }) as unknown as AgentSessionProjectionItem;
const sent = (id: string) => ({ hash: id.padEnd(8, "_"), item: item(id) });
const answer = (rows: TranscriptAnswer["rows"], over: Partial<TranscriptAnswer> = {}): TranscriptAnswer => ({
  session_id: "s", rows, start: "c-a", has_older: true, total: 9, abandoned_events: 0, transcript_revision: 5, ...over,
});
const held = applyAnswer(undefined, answer([sent("a"), sent("b"), sent("c")]));

describe("a transcript window", () => {
  it("becomes the answer: held rows where it says keep, the rest as sent", () => {
    const next = applyAnswer(held, answer([sent("z"), { keep: [1, 2] }, sent("d"), { keep: [0, 1] }]));
    expect(next.rows.map((row) => row.item.event?.id)).toEqual(["z", "b", "c", "d", "a"]);
    expect(next.rows[1]).toBe(held.rows[1]);
  });

  it("keeps its rows' identity when nothing changed", () => {
    expect(applyAnswer(held, answer([{ keep: [0, 3] }])).rows).toBe(held.rows);
  });

  it("refuses an answer to another window", () => {
    expect(() => applyAnswer(held, answer([{ keep: [2, 2] }]))).toThrow();
  });

  it("asks from where it starts, bounded until the reader opens it farther", () => {
    expect(askFor(undefined, {}, "head")).toEqual({ branch_mode: "head", limit: 200 });
    const base = { branch_mode: "head", have: "a_______b_______c_______", start: "c-a" };
    expect(askFor(held, {}, "head")).toEqual({ ...base, limit: FOLLOWED_ROWS });
    expect(askFor(held, { extend: 200 }, "head")).toEqual({ ...base, extend: 200 });
    const opened = applyAnswer(held, answer([{ keep: [0, 3] }]), { extend: 200 });
    // Rows opened farther back in a session that has continued elsewhere.
    expect(applyAnswer(held, { ...answer([{ keep: [0, 3] }]), session_id: "new-head" }, { extend: 200 }).expanded).toBe(false);
    expect(askFor(opened, {}, "head")).toEqual(base);
  });

  it("shows only its newest rows when that is all it is for", () => {
    expect(askFor(undefined, {}, "head", 40)).toEqual({ branch_mode: "head", limit: 40 });
    expect(askFor(held, {}, "head", 40)).toMatchObject({ start: "c-a", limit: 40 });
  });

  it("opens an all-tool stretch farther at once", () => {
    const tools = (rows: number): TranscriptWindow => ({
      ...held,
      rows: Array.from({ length: 200 }, (_, at) => ({ hash: "x", item: item(`${at}`, null, at < rows ? { role: "tool" } : {}) })),
    });
    expect(extendBy(tools(140))).toBe(1000);
    expect(extendBy(tools(40))).toBe(200);
  });

  it("is saved from a row the server can place", () => {
    const rows = [sent("a"), { hash: "input___", item: item("input", null) }, sent("b"), sent("c")];
    const saved = newestRows({ ...held, rows, hasOlder: false }, 3);
    expect(saved.rows.map((row) => row.item.event?.id)).toEqual(["b", "c"]);
    expect(saved).toMatchObject({ start: "c-b", hasOlder: true });
  });
});
