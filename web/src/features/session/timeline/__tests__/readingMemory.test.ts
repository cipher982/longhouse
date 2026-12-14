import { afterEach, describe, expect, it } from "vitest";
import type { TimelineItem } from "@/shared/session/model";
import {
  forgetAllReading,
  newestItemTime,
  recallReading,
  rememberReading,
  unseenStart,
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

  it("finds the first row after what was seen and the user message that opened its turn", () => {
    // Seen through the sent message: the reply's work and answer are new.
    expect(unseenStart(items, ms(3))).toEqual({ first: 3, turnStart: 2 });
    // Left before the message echoed: the message itself is the first new row.
    expect(unseenStart(items, ms(2))).toEqual({ first: 2, turnStart: 2 });
  });

  it("reports nothing new when the reader saw the tail", () => {
    expect(unseenStart(items, ms(6))).toBeNull();
    expect(unseenStart(items, null)).toBeNull();
  });

  it("has no turn start when no user message is loaded above the new rows", () => {
    expect(unseenStart([message(2, "assistant", 2), message(6, "assistant", 6)], ms(3))).toEqual({
      first: 1,
      turnStart: null,
    });
  });

  it("keeps a bounded number of sessions, dropping the least recently written", () => {
    for (let i = 0; i < 55; i += 1) {
      rememberReading(`s${i}`, { atBottom: true, seenThrough: i, rowId: null, rowOffset: 0 });
    }
    expect(recallReading("s0")).toBeUndefined();
    expect(recallReading("s54")?.seenThrough).toBe(54);
  });
});
