import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { TimelineSessionCard } from "@/shared/api/agents";
import { isActivityExecuting } from "@/shared/session/activityEvidence";
import { useActivityExpiryClock } from "../useActivityExpiryClock";

function card(validUntil: string): TimelineSessionCard {
  return {
    thread_id: "s1",
    head: { id: "s1", session_state: { activity: { state: "executing", valid_until: validUntil } } },
  } as unknown as TimelineSessionCard;
}

describe("useActivityExpiryClock", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-11-28T12:00:00.000Z"));
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("ticks right after the earliest activity window expires, not at the next minute", () => {
    const cards = [card("2026-11-28T12:00:12.000Z")];
    const { result } = renderHook(() => useActivityExpiryClock(cards));
    const activity = cards[0].head!.session_state.activity;
    expect(isActivityExecuting(activity, result.current)).toBe(true);

    act(() => {
      vi.advanceTimersByTime(11_000);
    });
    expect(isActivityExecuting(activity, result.current)).toBe(true);

    act(() => {
      vi.advanceTimersByTime(1_100);
    });
    expect(isActivityExecuting(activity, result.current)).toBe(false);
  });

  it("does not schedule anything for windows already past or absent", () => {
    const cards = [card("2026-11-28T11:59:00.000Z")];
    renderHook(() => useActivityExpiryClock(cards));
    expect(vi.getTimerCount()).toBe(0);
  });
});
