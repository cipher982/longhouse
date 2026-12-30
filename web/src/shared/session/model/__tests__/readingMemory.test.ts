import { afterEach, describe, expect, it } from "vitest";
import type { TimelineItem } from "../types";
import {
  forgetAllReading,
  isReadingPromptEvent,
  isSessionRunningState,
  lastTurnRange,
  newestItemTime,
  parseReadingMemory,
  recallReading,
  rememberReading,
  resolveReturnPlacement,
  RETURN_TOP_GAP,
  TURN_CONTEXT_VIEWPORT_FRACTION,
  unseenRange,
  type ReadingMemory,
  type ReadingRow,
} from "../readingMemory";

const at = (minute: number) => `2026-04-15T10:${String(minute).padStart(2, "0")}:00Z`;
const ms = (minute: number) => Date.parse(at(minute));
const message = (id: number, role: string, minute: number): TimelineItem =>
  ({ kind: "message", event: { id, role, timestamp: at(minute) } }) as unknown as TimelineItem;
const tools = (key: string, minutes: number[]): TimelineItem =>
  ({
    kind: "activity_group",
    group: {
      key,
      timestamp: at(minutes[0]),
      anchorId: 0,
      interactions: minutes.map((minute, i) => ({
        key: `${key}-${i}`,
        timestamp: at(minute),
        resultEvent: { timestamp: at(minute) },
      })),
    },
  }) as unknown as TimelineItem;

const row = (
  key: string,
  minute: number | null,
  opts: Partial<ReadingRow> = {},
): ReadingRow => ({
  key,
  isPrompt: false,
  isReply: false,
  phase: null,
  timestampMs: minute === null ? null : ms(minute),
  ...opts,
});

afterEach(() => forgetAllReading());

describe("readingMemory", () => {
  const items = [
    message(1, "user", 1),
    message(2, "assistant", 2),
    message(3, "user", 3),
    tools("work", [4, 5]),
    message(6, "assistant", 6),
  ];

  it("dates a group by its newest call", () => {
    expect(newestItemTime(items.slice(0, 4))).toBe(ms(5));
  });

  it("finds unseen rows, turn start, and answer preferring final_answer over commentary", () => {
    const rows = [
      row("u1", 1, { isPrompt: true }),
      row("a1", 2, { isReply: true, phase: "commentary" }),
      row("w1", 4),
      row("a2", 6, { isReply: true, phase: "final_answer" }),
    ];
    expect(unseenRange(rows, ms(1))).toEqual({ first: 1, turnStart: 0, answer: 3 });
    expect(unseenRange(rows, ms(6))).toBeNull();
    expect(unseenRange(rows, null)).toBeNull();
  });

  it("falls back to the first non-commentary reply when no final_answer phase is tagged", () => {
    const rows = [
      row("u1", 1, { isPrompt: true }),
      row("c1", 2, { isReply: true, phase: "commentary" }),
      row("a1", 3, { isReply: true }),
      row("a2", 4, { isReply: true }),
    ];
    expect(unseenRange(rows, ms(1))).toEqual({ first: 1, turnStart: 0, answer: 2 });
  });

  it("reads the last turn of several unseen ones and ignores undated live previews", () => {
    const multiTurn = [
      row("u0", 1, { isPrompt: true }),
      row("u1", 2, { isPrompt: true }),
      row("a1", 3, { isReply: true, phase: "commentary" }),
      row("u2", 4, { isPrompt: true }),
      row("a2", 5, { isReply: true, phase: "final_answer" }),
    ];
    expect(unseenRange(multiTurn, ms(1))).toEqual({ first: 3, turnStart: 3, answer: 4 });

    const withLive = [
      row("u1", 1, { isPrompt: true }),
      row("c1", 2, { isReply: true, phase: "commentary" }),
      row("live", null, { isReply: true, phase: "final_answer" }),
    ];
    expect(unseenRange(withLive, ms(1))).toEqual({ first: 1, turnStart: 0, answer: 1 });

    expect(isReadingPromptEvent({ role: "user", input_origin: { origin: "user" } })).toBe(true);
    expect(isReadingPromptEvent({ role: "user", input_origin: { origin: "wake" } })).toBe(false);
    expect(isReadingPromptEvent({ role: "user", input_origin: { origin: "longhouse" } })).toBe(false);
    expect(isReadingPromptEvent({ role: "assistant" })).toBe(false);
  });

  it("ignores undated/live rows when scanning for unseen boundaries", () => {
    const rows = [
      row("u1", 1, { isPrompt: true }),
      row("a1", 2, { isReply: true }),
      row("live", null, { isReply: true }),
    ];
    expect(unseenRange(rows, ms(2))).toBeNull();
  });

  it("lands at turn start when prompt and answer fit within the context band", () => {
    const rows = [
      row("u1", 1, { isPrompt: true }),
      row("steps", 2),
      row("a1", 3, { isReply: true, phase: "final_answer" }),
    ];
    const tops: Record<string, number> = { u1: 100, steps: 180, a1: 240 };
    expect(
      resolveReturnPlacement({
        memory: { atBottom: true, seenThrough: ms(1), rowId: null, rowOffset: 0 },
        expired: false,
        initialUnread: false,
        isRunning: false,
        rows,
        measureTop: (key) => tops[key] ?? null,
        viewportHeight: 600,
      }),
    ).toEqual({ kind: "place", target: { key: "u1", gap: RETURN_TOP_GAP, reason: "turn_start" } });
  });

  it("lands at the start of the final answer when work or commentary pushes it past the context band", () => {
    const rows = [
      row("u1", 1, { isPrompt: true }),
      row("c1", 2, { isReply: true, phase: "commentary" }),
      row("steps", 3),
      row("a1", 4, { isReply: true, phase: "final_answer" }),
    ];
    const gap = Math.ceil(600 * TURN_CONTEXT_VIEWPORT_FRACTION) + 20;
    const tops: Record<string, number> = { u1: 0, c1: 100, steps: 220, a1: gap };
    expect(
      resolveReturnPlacement({
        memory: { atBottom: true, seenThrough: ms(1), rowId: null, rowOffset: 0 },
        expired: false,
        initialUnread: false,
        isRunning: false,
        rows,
        measureTop: (key) => tops[key] ?? null,
        viewportHeight: 600,
      }),
    ).toEqual({ kind: "place", target: { key: "a1", gap: RETURN_TOP_GAP, reason: "answer_start" } });
  });

  it("keeps waiting while a remembered tail session has not received catch-up rows yet", () => {
    const rows = [row("u1", 1, { isPrompt: true }), row("a1", 2, { isReply: true })];
    expect(
      resolveReturnPlacement({
        memory: { atBottom: true, seenThrough: ms(2), rowId: null, rowOffset: 0 },
        expired: false,
        initialUnread: false,
        isRunning: false,
        rows,
        measureTop: () => 0,
        viewportHeight: 600,
      }),
    ).toEqual({ kind: "wait" });
    expect(
      resolveReturnPlacement({
        memory: { atBottom: true, seenThrough: ms(2), rowId: null, rowOffset: 0 },
        expired: false,
        settled: true,
        initialUnread: false,
        isRunning: false,
        rows,
        measureTop: () => 0,
        viewportHeight: 600,
      }),
    ).toEqual({ kind: "none" });
    expect(
      resolveReturnPlacement({
        memory: { atBottom: true, seenThrough: ms(2), rowId: null, rowOffset: 0 },
        expired: true,
        initialUnread: false,
        isRunning: false,
        rows,
        measureTop: () => 0,
        viewportHeight: 600,
      }),
    ).toEqual({ kind: "none" });
  });

  it("restores a paused mid-read row directly and waits until that row is drawn", () => {
    const rows = [row("u1", 1, { isPrompt: true }), row("a1", 2, { isReply: true })];
    expect(
      resolveReturnPlacement({
        memory: { atBottom: false, seenThrough: ms(2), rowId: "a1", rowOffset: -40 },
        expired: false,
        initialUnread: false,
        isRunning: false,
        rows,
        measureTop: () => null,
        viewportHeight: 600,
      }),
    ).toEqual({ kind: "wait" });
    expect(
      resolveReturnPlacement({
        memory: { atBottom: false, seenThrough: ms(2), rowId: "a1", rowOffset: -40 },
        expired: false,
        initialUnread: false,
        isRunning: false,
        rows,
        measureTop: (key) => (key === "a1" ? 200 : null),
        viewportHeight: 600,
      }),
    ).toEqual({ kind: "place", target: { key: "a1", gap: -40, reason: "restore" } });
  });

  describe("a message sent since ends an older place", () => {
    // The phone was left on turn 1; turns 2 and 3 were sent from another device.
    const rows = [
      row("u1", 1, { isPrompt: true }),
      row("a1", 2, { isReply: true }),
      row("u2", 3, { isPrompt: true }),
      row("a2", 4, { isReply: true }),
      row("u3", 5, { isPrompt: true }),
      row("a3", 6, { isReply: true }),
    ];
    const tops: Record<string, number> = { u1: 0, a1: 200, u2: 1000, a2: 1200, u3: 2000, a3: 2200 };
    const land = (memory: ReadingMemory, drawn = rows, expired = false) =>
      resolveReturnPlacement({
        memory,
        expired,
        initialUnread: false,
        isRunning: false,
        rows: drawn,
        measureTop: (key) => (drawn.some((r) => r.key === key) ? tops[key] : null),
        viewportHeight: 600,
      });
    const lastSent = { kind: "place", target: { key: "u3", gap: RETURN_TOP_GAP, reason: "turn_start" } };
    const restored = (key: string) => ({ kind: "place", target: { key, gap: -40, reason: "restore" } });

    it("whether the reader left at the tail or partway up", () => {
      expect(land({ atBottom: true, seenThrough: ms(1), rowId: null, rowOffset: 0 })).toEqual(lastSent);
      expect(land({ atBottom: false, seenThrough: ms(2), rowId: "a1", rowOffset: -40 })).toEqual(lastSent);
      expect(land({ atBottom: false, seenThrough: null, rowId: "a1", rowOffset: -40 })).toEqual(lastSent);
    });

    it("even when the remembered row is no longer loaded", () => {
      expect(land({ atBottom: false, seenThrough: ms(2), rowId: "a1", rowOffset: -40 }, rows.slice(2))).toEqual(lastSent);
      expect(land({ atBottom: false, seenThrough: ms(2), rowId: "a1", rowOffset: -40 }, rows.slice(2), true)).toEqual({ kind: "none" });
    });

    it("but a reader who scrolled up past a message they had seen keeps their place", () => {
      expect(land({ atBottom: false, seenThrough: ms(6), rowId: "a1", rowOffset: -40 })).toEqual(restored("a1"));
    });

    it("and so does one partway through the reply to it", () => {
      expect(land({ atBottom: false, seenThrough: ms(2), rowId: "a3", rowOffset: -40 })).toEqual(restored("a3"));
    });
  });

  it("opens a cold unread finished turn at its prompt or final answer, never a running session", () => {
    const rows = [
      row("u1", 1, { isPrompt: true }),
      row("a1", 2, { isReply: true }),
      row("u2", 3, { isPrompt: true }),
      row("c2", 4, { isReply: true, phase: "commentary" }),
      row("a2", 5, { isReply: true, phase: "final_answer" }),
    ];
    expect(lastTurnRange(rows)).toEqual({ first: 2, turnStart: 2, answer: 4 });
    const tops: Record<string, number> = { u1: 0, a1: 200, u2: 400, c2: 500, a2: 950 };
    expect(
      resolveReturnPlacement({
        memory: null,
        expired: false,
        initialUnread: true,
        isRunning: false,
        rows,
        measureTop: (key) => tops[key] ?? null,
        viewportHeight: 600,
      }),
    ).toEqual({ kind: "place", target: { key: "a2", gap: RETURN_TOP_GAP, reason: "answer_start" } });
    expect(
      resolveReturnPlacement({
        memory: null,
        expired: false,
        initialUnread: true,
        isRunning: true,
        rows,
        measureTop: (key) => tops[key] ?? null,
        viewportHeight: 600,
      }),
    ).toEqual({ kind: "none" });
    // Empty first render before rows arrive must stay armed for unread cold open.
    expect(
      resolveReturnPlacement({
        memory: null,
        expired: false,
        initialUnread: true,
        isRunning: false,
        rows: [],
        measureTop: () => null,
        viewportHeight: 600,
      }),
    ).toEqual({ kind: "wait" });
  });

  it("falls back to first_unseen when only tool/work rows arrived after the reader left", () => {
    const rows = [
      row("u1", 1, { isPrompt: true }),
      row("w1", 2),
      row("w2", 3),
    ];
    const tops: Record<string, number> = { u1: 0, w1: 300, w2: 600 };
    expect(
      resolveReturnPlacement({
        memory: { atBottom: true, seenThrough: ms(2), rowId: null, rowOffset: 0 },
        expired: false,
        initialUnread: false,
        isRunning: false,
        rows,
        measureTop: (key) => tops[key] ?? null,
        viewportHeight: 600,
      }),
    ).toEqual({ kind: "place", target: { key: "w2", gap: RETURN_TOP_GAP, reason: "first_unseen" } });
  });

  it("validates serialized memories and recognizes active session states", () => {
    expect(parseReadingMemory('{"atBottom":true,"seenThrough":123,"rowId":null,"rowOffset":0}')).toEqual({
      atBottom: true,
      seenThrough: 123,
      rowId: null,
      rowOffset: 0,
    });
    expect(parseReadingMemory("{bad json")).toBeNull();
    expect(parseReadingMemory({ atBottom: "yes" })).toBeNull();
    expect(isSessionRunningState("idle", 1)).toBe(true);
    expect(isSessionRunningState("executing", 0)).toBe(true);
    expect(isSessionRunningState("quiescent", 0)).toBe(false);
    expect(isSessionRunningState("idle", null)).toBe(false);
  });

  it("keeps a bounded number of sessions, dropping the least recently written", () => {
    for (let i = 0; i < 55; i += 1) {
      rememberReading(`s${i}`, { atBottom: true, seenThrough: i, rowId: null, rowOffset: 0 });
    }
    expect(recallReading("s0")).toBeUndefined();
    expect(recallReading("s54")?.seenThrough).toBe(54);
  });
});
