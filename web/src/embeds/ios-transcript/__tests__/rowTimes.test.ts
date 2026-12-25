import { describe, expect, it } from "vitest";
import { agoText } from "../liveLine";
import { stampTimes } from "../rowTimes";
import type { TranscriptItem } from "../types";

const clock = { timeZone: "UTC", hourCycle: "h23" } as const;
const at = (stamp: string) => Date.parse(`2026-11-${stamp}:00Z`);
const now = at("15T20:00");
const row = (stamp: string, extra: Partial<TranscriptItem> = {}): TranscriptItem => ({ id: stamp, kind: "message", atMs: at(stamp), ...extra });
const times = (items: TranscriptItem[]) => stampTimes(items, clock, now).map((item) => item.time);

describe("stampTimes", () => {
  it("says the time only where the clock has moved on five minutes", () => {
    expect(times([row("15T19:00"), row("15T19:01"), row("15T19:04"), row("15T19:06"), row("15T19:20")])).toEqual(["19:00", undefined, undefined, "19:06", "19:20"]);
  });

  it("names a day once, where it starts", () => {
    expect(times([row("02T10:00"), row("13T10:00"), row("13T11:00"), row("15T10:00"), row("15T11:00")])).toEqual(["Nov 2 10:00", "Fri 10:00", "11:00", "Sun 10:00", "11:00"]);
  });

  it("adds the year to an old day, even on today's date", () => {
    const lastYear = { ...row("15T10:00"), atMs: Date.parse("2025-11-15T10:00:00Z") };
    expect(times([lastYear, row("15T10:00")])).toEqual(["Nov 15, 2025 10:00", "Sun 10:00"]);
  });

  it("names the next row's day when a folded step was the first to reach it", () => {
    const night = row("14T23:58", { steps: [row("14T23:58"), row("15T00:01")] });
    const stamped = stampTimes([night, row("15T10:00")], clock, now);
    expect(stamped.map((item) => item.time)).toEqual(["Sat 23:58", "Sun 10:00"]);
    expect(stamped[0].steps?.map((step) => step.time)).toEqual([undefined, "Sun 00:01"]);
  });

  it("goes by the minute inside a stack, without repeating the stack's own time", () => {
    const steps = [row("15T19:00"), row("15T19:00"), row("15T19:01")];
    const [shown, , quiet] = stampTimes([row("15T19:00", { steps }), row("15T19:01"), row("15T19:02", { steps: [row("15T19:02")] })], clock, now);
    expect(shown.steps?.map((step) => step.time)).toEqual([undefined, undefined, "19:01"]);
    // This stack shows no time, so its first step does.
    expect([quiet.time, quiet.steps?.[0].time]).toEqual([undefined, "19:02"]);
  });

  it("skips a row that has no time", () => {
    expect(times([row("15T19:00"), { id: "live", kind: "live" }, row("15T19:01")])).toEqual(["19:00", undefined, undefined]);
  });
});

it("agoText keeps the minutes past an hour", () => {
  const ago = (minutes: number) => agoText(now - minutes * 60_000, now);
  expect([-1, 0, 12, 72, 60 * 50].map(ago)).toEqual(["just now", "just now", "12 min ago", "1h 12m ago", "2d ago"]);
});
