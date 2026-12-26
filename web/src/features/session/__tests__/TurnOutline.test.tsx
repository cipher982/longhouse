import { act, fireEvent, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { TimelineItem } from "@/shared/session/model";
import {
  buildTickMarks,
  deriveTurnOutline,
  formatTurnBreak,
  formatTurnClock,
  formatTurnRelativeAge,
  HOVER_OPEN_DELAY_MS,
  MAX_TICK_MARKS,
  mergeTurnOutline,
  TurnOutline,
  type TurnOutlineTurn,
} from "../TurnOutline";

function userMessageItem(id: number, timestamp: string, text: string): TimelineItem {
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
    },
  };
}

function assistantMessageItem(id: number, timestamp: string, text: string): TimelineItem {
  return {
    kind: "message",
    event: {
      id,
      role: "assistant",
      content_text: text,
      tool_name: null,
      tool_input_json: null,
      tool_output_text: null,
      tool_call_id: null,
      timestamp,
      in_active_context: true,
    },
  };
}

describe("formatTurnRelativeAge", () => {
  const now = Date.parse("2026-12-26T20:33:00Z");

  it("formats exact boundaries across seconds, minutes, hours, days, and weeks", () => {
    expect(formatTurnRelativeAge("2026-12-26T20:32:01Z", now)).toBe("just now");
    expect(formatTurnRelativeAge("2026-12-26T20:35:00Z", now)).toBe("just now");
    expect(formatTurnRelativeAge("2026-12-26T20:32:00Z", now)).toBe("1m ago");
    expect(formatTurnRelativeAge("2026-12-26T19:34:00Z", now)).toBe("59m ago");
    expect(formatTurnRelativeAge("2026-12-26T19:33:00Z", now)).toBe("1h ago");
    expect(formatTurnRelativeAge("2026-12-25T21:33:00Z", now)).toBe("23h ago");
    expect(formatTurnRelativeAge("2026-12-25T20:33:00Z", now)).toBe("1d ago");
    expect(formatTurnRelativeAge("2026-12-25T16:33:00Z", now)).toBe("1d 4h ago");
    expect(formatTurnRelativeAge("2026-12-19T21:33:00Z", now)).toBe("6d 23h ago");
    expect(formatTurnRelativeAge("2026-12-19T20:33:00Z", now)).toBe("7d ago");
    expect(formatTurnRelativeAge("2026-12-14T15:00:00Z", now)).toBe("12d ago");
  });

  it("handles naive UTC timestamps and invalid inputs", () => {
    expect(formatTurnRelativeAge("2026-12-26T19:55:00", now)).toBe("38m ago");
    expect(formatTurnRelativeAge("not-a-date", now)).toBe("");
  });
});

describe("formatTurnClock", () => {
  const now = Date.parse("2026-12-26T20:33:00Z");

  it("switches from weekday to month+day at 6 days and includes year across years", () => {
    const recentIso = "2026-12-25T16:16:00Z";
    const recentDate = new Date(recentIso);
    const weekday = recentDate.toLocaleDateString(undefined, { weekday: "short" });
    expect(formatTurnClock(recentIso, now)).toContain(weekday);

    const oldSameYearIso = "2026-12-12T19:28:00Z";
    const oldSameYearDate = new Date(oldSameYearIso);
    const monthDay = oldSameYearDate.toLocaleDateString(undefined, { month: "short", day: "numeric" });
    expect(formatTurnClock(oldSameYearIso, now)).toContain(monthDay);
    expect(formatTurnClock(oldSameYearIso, now)).not.toContain("2026");

    const priorYearIso = "2025-12-12T19:28:00Z";
    expect(formatTurnClock(priorYearIso, now)).toContain("2025");
  });

  it("returns empty string for invalid timestamps", () => {
    expect(formatTurnClock("not-a-date", now)).toBe("");
  });
});

describe("formatTurnBreak", () => {
  const now = new Date(2026, 11, 26, 15, 33, 0).getTime();

  it("returns null for invalid, out-of-order, or under-3h gaps", () => {
    expect(formatTurnBreak("not-a-date", "2026-12-25T16:59:00Z", now)).toBeNull();
    expect(formatTurnBreak("2026-12-25T18:00:00Z", "2026-12-25T10:00:00Z", now)).toBeNull();
    expect(formatTurnBreak("2026-12-25T14:00:00Z", "2026-12-25T16:59:59Z", now)).toBeNull();
  });

  it("formats exact 3h, same-day, 23h30m, cross-day, and older breaks cleanly", () => {
    const exact3hStart = new Date(2026, 11, 25, 10, 0, 0).toISOString();
    const exact3hNext = new Date(2026, 11, 25, 13, 0, 0).toISOString();
    expect(formatTurnBreak(exact3hStart, exact3hNext, now)).toBe("3h break");

    const prevNight = new Date(2026, 11, 24, 23, 0, 0).toISOString();
    const nextMorningDate = new Date(2026, 11, 25, 11, 0, 0);
    const expectedDay = nextMorningDate.toLocaleDateString(undefined, { weekday: "short" });
    expect(formatTurnBreak(prevNight, nextMorningDate.toISOString(), now)).toBe(
      `12h break · ${expectedDay}`,
    );

    // 23h30m stays "23h break" instead of rounding prematurely to "1d break".
    const nearlyOneDay = new Date(2026, 11, 25, 22, 30, 0);
    expect(formatTurnBreak(prevNight, nearlyOneDay.toISOString(), now)).toBe(
      `23h break · ${expectedDay}`,
    );

    // A 12h break three weeks ago shows month + day, not an ambiguous weekday.
    const oldPrev = new Date(2026, 11, 3, 23, 0, 0).toISOString();
    const oldNextDate = new Date(2026, 11, 4, 11, 0, 0);
    const expectedOldDay = oldNextDate.toLocaleDateString(undefined, {
      month: "short",
      day: "numeric",
    });
    expect(formatTurnBreak(oldPrev, oldNextDate.toISOString(), now)).toBe(
      `12h break · ${expectedOldDay}`,
    );
  });
});

describe("deriveTurnOutline", () => {
  it("starts one turn per user message, ignoring assistant/tool rows", () => {
    const items: TimelineItem[] = [
      userMessageItem(1, "2026-04-15T15:22:00Z", "Investigate and fix the archive upload stall please"),
      assistantMessageItem(2, "2026-04-15T15:22:34Z", "On it."),
      userMessageItem(3, "2026-04-15T16:00:00Z", "Also check the sauron monitor while you're at it"),
    ];
    const turns = deriveTurnOutline(items);
    expect(turns).toHaveLength(2);
    expect(turns[0]).toMatchObject({ eventId: 1, timestamp: "2026-04-15T15:22:00Z" });
    expect(turns[1]).toMatchObject({ eventId: 3, timestamp: "2026-04-15T16:00:00Z" });
  });

  it("clips the ask preview to 96 characters", () => {
    const longAsk =
      "Investigate and fix the archive upload stall because it has been failing silently for more than a full week across every machine";
    const turns = deriveTurnOutline([userMessageItem(1, "2026-04-15T15:22:00Z", longAsk)]);
    expect(turns[0].askPreview).toBe(longAsk.slice(0, 96));
    expect(turns[0].askPreview.length).toBe(96);
  });

  it("returns an empty list when no user message has loaded", () => {
    expect(deriveTurnOutline([assistantMessageItem(1, "2026-04-15T15:22:00Z", "hi")])).toEqual([]);
  });
});

describe("mergeTurnOutline", () => {
  const indexed = [
    { event_id: "u1", timestamp: "2026-11-14T10:00:00Z", preview: "first ask" },
    { event_id: "u2", timestamp: "2026-11-14T11:00:00Z", preview: '<pasted_content id="p">log</pasted_content> second ask' },
    { event_id: "u3", timestamp: "2026-11-14T12:00:00Z", preview: "rewound away" },
  ];
  const loaded = (id: string, timestamp: string): TurnOutlineTurn => ({
    key: `turn-${id}`,
    eventId: id,
    timestamp,
    askPreview: id,
  });

  it("puts indexed turns older than the loaded window before the loaded turns", () => {
    const turns = mergeTurnOutline(indexed, [loaded("u4", "2026-11-14T13:00:00Z")], Date.parse("2026-11-14T11:30:00Z"));
    expect(turns.map((turn) => turn.eventId)).toEqual(["u1", "u2", "u4"]);
    expect(turns[1].askPreview).toBe("[pasted text] second ask");
  });

  it("lets the loaded window decide inside it, so a rewound turn disappears at once", () => {
    const turns = mergeTurnOutline(indexed, [loaded("u4", "2026-11-14T13:00:00Z")], Date.parse("2026-11-14T11:30:00Z"));
    expect(turns.some((turn) => turn.eventId === "u3")).toBe(false);
  });

  it("uses only the loaded thread when the whole session is loaded, and only the index before anything is", () => {
    const all = [loaded("u1", "2026-11-14T10:00:00Z")];
    expect(mergeTurnOutline(indexed, all, Number.NEGATIVE_INFINITY)).toBe(all);
    expect(mergeTurnOutline(indexed, [], Number.POSITIVE_INFINITY).map((turn) => turn.eventId)).toEqual(["u1", "u2", "u3"]);
  });

  it("keeps a turn that is both indexed and loaded once, as loaded", () => {
    const window = [loaded("u2", "2026-11-14T11:00:00Z")];
    const turns = mergeTurnOutline(indexed, window, Date.parse("2026-11-14T11:00:00Z"));
    expect(turns.map((turn) => turn.eventId)).toEqual(["u1", "u2"]);
    expect(turns[1]).toBe(window[0]);
  });

  it("does not repeat a prompt whose image block opens the loaded window", () => {
    const window = [loaded("u2-image-1", "2026-11-14T11:00:00Z"), loaded("u4", "2026-11-14T13:00:00Z")];
    const turns = mergeTurnOutline(indexed, window, Date.parse("2026-11-14T11:00:00Z"));
    expect(turns.map((turn) => turn.eventId)).toEqual(["u1", "u2", "u4"]);
  });

  it("falls back to the loaded thread without an index", () => {
    const only = [loaded("u9", "2026-11-14T13:00:00Z")];
    expect(mergeTurnOutline(null, only, 0)).toBe(only);
  });
});

describe("buildTickMarks", () => {
  it("keeps 1:1 ticks up to MAX_TICK_MARKS and marks past/current/running accurately", () => {
    const ticks = buildTickMarks(4, 2, 3);
    expect(ticks).toHaveLength(4);
    expect(ticks.map((t) => t.isPast)).toEqual([true, true, false, false]);
    expect(ticks.map((t) => t.isCurrent)).toEqual([false, false, true, false]);
    expect(ticks.map((t) => t.isRunning)).toEqual([false, false, false, true]);
  });

  it("bins sessions longer than MAX_TICK_MARKS cleanly without overflowing", () => {
    const ticks = buildTickMarks(120, 60, 119);
    expect(ticks).toHaveLength(MAX_TICK_MARKS);
    expect(ticks.filter((t) => t.isCurrent)).toHaveLength(1);
    expect(ticks[MAX_TICK_MARKS - 1].isRunning).toBe(true);
  });
});

describe("TurnOutline", () => {
  const turns: TurnOutlineTurn[] = [
    { key: "turn-1", eventId: 1, timestamp: "2026-04-15T15:22:00Z", askPreview: "Investigate the stall" },
    { key: "turn-3", eventId: 3, timestamp: "2026-04-15T16:00:00Z", askPreview: "Check the monitor too" },
  ];

  afterEach(() => {
    vi.useRealTimers();
  });

  it("renders nothing when there are fewer than 2 turns", () => {
    const onSelectTurn = vi.fn();
    const empty = render(<TurnOutline turns={[]} onSelectTurn={onSelectTurn} />);
    expect(empty.container).toBeEmptyDOMElement();

    const single = render(<TurnOutline turns={[turns[0]]} onSelectTurn={onSelectTurn} />);
    expect(single.container).toBeEmptyDOMElement();
  });

  it("opens on hover after hover-intent delay, promotes hover-to-click cleanly, and jumps on turn select", () => {
    vi.useFakeTimers();
    const onSelectTurn = vi.fn();
    render(
      <TurnOutline
        turns={turns}
        runningTurnKey="turn-3"
        currentTurnKey="turn-3"
        onSelectTurn={onSelectTurn}
      />,
    );

    const trigger = screen.getByTestId("turn-ticks-trigger");
    expect(trigger).toHaveAttribute("aria-expanded", "false");

    // Brief sweep across the rail does not pop the card open.
    fireEvent.mouseEnter(trigger);
    act(() => {
      vi.advanceTimersByTime(HOVER_OPEN_DELAY_MS - 20);
    });
    expect(screen.queryByTestId("session-turn-outline")).toBeNull();
    fireEvent.mouseLeave(trigger);
    act(() => {
      vi.advanceTimersByTime(200);
    });
    expect(screen.queryByTestId("session-turn-outline")).toBeNull();

    // Hovering past the intent delay opens the card; clicking promotes it to click-open
    // so leaving the rail does not dismiss it.
    fireEvent.mouseEnter(trigger);
    act(() => {
      vi.advanceTimersByTime(HOVER_OPEN_DELAY_MS + 10);
    });
    expect(screen.getByTestId("session-turn-outline")).toBeInTheDocument();

    fireEvent.click(trigger);
    fireEvent.mouseLeave(trigger);
    act(() => {
      vi.advanceTimersByTime(300);
    });
    expect(screen.getByTestId("session-turn-outline")).toBeInTheDocument();

    const items = screen.getAllByTestId("session-turn-outline-item");
    expect(items).toHaveLength(2);
    expect(items[0].querySelector(".session-turn-outline__ember")).toBeNull();
    expect(items[1].querySelector(".session-turn-outline__ember")).not.toBeNull();
    expect(items[1]).toHaveClass("is-current");
    expect(items[1]).toHaveAttribute("aria-current", "true");

    fireEvent.click(items[0]);
    expect(onSelectTurn).toHaveBeenCalledTimes(1);
    expect(onSelectTurn).toHaveBeenCalledWith(turns[0]);
    expect(screen.queryByTestId("session-turn-outline")).toBeNull();
  });

  it("contains Escape so page-level handlers do not fire and supports pinning from the card", async () => {
    const onPinnedChange = vi.fn();
    const outerEscape = vi.fn();
    window.addEventListener("keydown", outerEscape);
    try {
      render(
        <TurnOutline
          turns={turns}
          currentTurnKey="turn-1"
          onSelectTurn={vi.fn()}
          onPinnedChange={onPinnedChange}
        />,
      );

      const trigger = screen.getByTestId("turn-ticks-trigger");
      await userEvent.click(trigger);
      expect(screen.getByTestId("session-turn-outline")).toBeInTheDocument();

      fireEvent.keyDown(window, { key: "Escape" });
      expect(screen.queryByTestId("session-turn-outline")).toBeNull();
      expect(outerEscape).not.toHaveBeenCalled();

      await userEvent.click(trigger);
      await userEvent.click(screen.getByTestId("turn-outline-pin"));
      expect(onPinnedChange).toHaveBeenCalledWith(true);
      expect(screen.queryByTestId("session-turn-outline")).toBeNull();
    } finally {
      window.removeEventListener("keydown", outerEscape);
    }
  });

  it("forwards pixel and line-mode wheel events over the tick rail to the scroll container", () => {
    const scroller = document.createElement("div");
    const scrollByMock = vi.fn();
    scroller.scrollBy = scrollByMock;

    render(
      <TurnOutline
        turns={turns}
        currentTurnKey="turn-1"
        onSelectTurn={vi.fn()}
        scrollContainer={scroller}
      />,
    );

    const trigger = screen.getByTestId("turn-ticks-trigger");
    const pixelEvent = new WheelEvent("wheel", { deltaY: 48, deltaMode: 0, cancelable: true });
    trigger.dispatchEvent(pixelEvent);
    expect(pixelEvent.defaultPrevented).toBe(true);
    expect(scrollByMock).toHaveBeenCalledWith({ top: 48, left: 0 });

    const lineEvent = new WheelEvent("wheel", { deltaY: 3, deltaMode: 1, cancelable: true });
    trigger.dispatchEvent(lineEvent);
    expect(lineEvent.defaultPrevented).toBe(true);
    expect(scrollByMock).toHaveBeenCalledWith({ top: 48, left: 0 });
  });

  it("renders a docked drawer in pinned mode and lets the user unpin it", async () => {
    const onSelectTurn = vi.fn();
    const onPinnedChange = vi.fn();
    render(
      <TurnOutline
        mode="pinned"
        turns={turns}
        runningTurnKey="turn-3"
        currentTurnKey="turn-3"
        onSelectTurn={onSelectTurn}
        onPinnedChange={onPinnedChange}
      />,
    );

    const items = screen.getAllByTestId("session-turn-outline-item");
    expect(items).toHaveLength(2);
    expect(items[1]).toHaveClass("is-current");

    await userEvent.click(items[0]);
    expect(onSelectTurn).toHaveBeenCalledWith(turns[0]);
    // Pinned drawer stays open after jumping.
    expect(screen.getByTestId("session-turn-outline")).toBeInTheDocument();

    await userEvent.click(screen.getByTestId("turn-outline-unpin"));
    expect(onPinnedChange).toHaveBeenCalledWith(false);
  });

  it("renders relative age, clock anchor, and quiet break dividers for multi-hour gaps", () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date(2026, 11, 26, 15, 33, 0));
    const multiDayTurns: TurnOutlineTurn[] = [
      { key: "turn-1", eventId: 1, timestamp: new Date(2026, 11, 24, 14, 28, 0).toISOString(), askPreview: "Start the job" },
      { key: "turn-2", eventId: 2, timestamp: new Date(2026, 11, 24, 15, 10, 0).toISOString(), askPreview: "Check status" },
      { key: "turn-3", eventId: 3, timestamp: new Date(2026, 11, 25, 11, 16, 0).toISOString(), askPreview: "Good morning" },
    ];

    render(
      <TurnOutline
        mode="pinned"
        turns={multiDayTurns}
        currentTurnKey="turn-3"
        onSelectTurn={vi.fn()}
      />,
    );

    const items = screen.getAllByTestId("session-turn-outline-item");
    expect(items).toHaveLength(3);
    expect(items[0]).toHaveTextContent("2d 1h ago");
    expect(items[2]).toHaveTextContent("1d 4h ago");

    // Only one break divider (between turn-2 and turn-3, 20h across midnight).
    const breaks = screen.getAllByTestId("session-turn-outline-break");
    expect(breaks).toHaveLength(1);
    expect(breaks[0].textContent).toMatch(/^20h break · /);

    // Advancing the shared relative-time clock refreshes displayed ages.
    act(() => {
      vi.advanceTimersByTime(60 * 60 * 1000);
    });
    expect(screen.getAllByTestId("session-turn-outline-item")[2]).toHaveTextContent("1d 5h ago");
  });
});
