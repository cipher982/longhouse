import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const sent = vi.hoisted(() => ({ batches: [] as unknown[] }));

vi.mock("@/shared/api/telemetry", () => ({
  sendTimelinePaintBeacon: (batch: unknown) => sent.batches.push(batch),
}));

import {
  markTimelineViewCommitted,
  noteTimelineFrameArrival,
  pendingTimelineArrivalsForTest,
  recordTimelineStreamSkew,
  resetTimelinePaintBeaconForTest,
} from "../timelinePaintBeacon";

function setHidden(hidden: boolean) {
  Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
}

function hideTab() {
  setHidden(true);
  document.dispatchEvent(new Event("visibilitychange"));
}

function showTab() {
  setHidden(false);
  document.dispatchEvent(new Event("visibilitychange"));
}

describe("timelinePaintBeacon", () => {
  let now = 1000;

  beforeEach(() => {
    vi.useFakeTimers();
    sent.batches = [];
    resetTimelinePaintBeaconForTest();
    setHidden(false);
    now = 1000;
    vi.spyOn(performance, "now").mockImplementation(() => now);
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((callback) => {
      now += 16;
      return window.setTimeout(() => callback(now), 0) as unknown as number;
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  function flushFrames() {
    vi.advanceTimersByTime(1);
    vi.advanceTimersByTime(1);
  }

  it("times arrival to the paint after the view commits, with the server hop's inputs", () => {
    vi.setSystemTime(50_000);
    recordTimelineStreamSkew(49_000); // client clock 1 s ahead
    noteTimelineFrameArrival("rail", { sessionId: "s-1", serverNowMs: 48_980 });
    now += 4; // React commits
    markTimelineViewCommitted("rail");
    flushFrames();
    vi.advanceTimersByTime(10_000); // the batch timer

    expect(sent.batches).toHaveLength(1);
    const batch = sent.batches[0] as { clock_skew_ms: number; samples: Array<Record<string, unknown>> };
    expect(batch.clock_skew_ms).toBe(1000);
    expect(batch.samples).toEqual([
      { view: "rail", session_id: "s-1", arrival_to_paint_ms: 20, server_now_ms: 48_980, painted_at_ms: expect.any(Number) },
    ]);
  });

  it("skips frames that arrive or paint while the tab is hidden", () => {
    setHidden(true);
    noteTimelineFrameArrival("rail", { sessionId: "hidden-arrival" });
    setHidden(false);
    noteTimelineFrameArrival("rail", { sessionId: "hidden-paint" });
    markTimelineViewCommitted("rail");
    setHidden(true);
    flushFrames();
    setHidden(false);
    vi.advanceTimersByTime(10_000);
    expect(sent.batches).toEqual([]);
  });

  it("sends one sample per commit, timed from the oldest arrival it shows", () => {
    noteTimelineFrameArrival("rail", { sessionId: "first", serverNowMs: 1 });
    now += 30;
    noteTimelineFrameArrival("rail", { sessionId: "second", serverNowMs: 2 });
    now += 4;
    markTimelineViewCommitted("rail");
    flushFrames();
    vi.advanceTimersByTime(10_000);

    expect(sent.batches).toHaveLength(1);
    const samples = (sent.batches[0] as { samples: Array<Record<string, unknown>> }).samples;
    expect(samples).toEqual([expect.objectContaining({ session_id: "first", arrival_to_paint_ms: 50, server_now_ms: 1 })]);
  });

  it("forgets arrivals when the tab hides, so the commit after it returns is not a paint", () => {
    noteTimelineFrameArrival("rail", { sessionId: "before-hide" });
    hideTab();
    expect(pendingTimelineArrivalsForTest("rail")).toBe(0);
    now += 30_000; // away for half a minute
    showTab();
    markTimelineViewCommitted("rail"); // the refetch on return commits
    flushFrames();
    vi.advanceTimersByTime(10_000);
    expect(sent.batches).toEqual([]);
  });

  it("drops a paint that was scheduled before the tab hid and ran after it came back", () => {
    noteTimelineFrameArrival("rail", { sessionId: "s-1" });
    markTimelineViewCommitted("rail");
    hideTab();
    now += 30_000;
    showTab();
    flushFrames(); // rAF resumes only now
    vi.advanceTimersByTime(10_000);
    expect(sent.batches).toEqual([]);
  });

  it("keeps views apart and batches twenty commits into one beacon", () => {
    for (let index = 0; index < 20; index += 1) {
      noteTimelineFrameArrival("timeline", { sessionId: `t-${index}` });
      noteTimelineFrameArrival("timeline", { sessionId: `t-${index}-b` });
      markTimelineViewCommitted("timeline");
      flushFrames();
    }
    noteTimelineFrameArrival("rail", { sessionId: "rail-only" });
    expect(sent.batches).toHaveLength(1);
    const samples = (sent.batches[0] as { samples: Array<{ view: string; session_id: string }> }).samples;
    expect(samples).toHaveLength(20);
    expect(samples.map((sample) => sample.session_id)).toEqual(Array.from({ length: 20 }, (_, index) => `t-${index}`));
    expect(pendingTimelineArrivalsForTest("rail")).toBe(1);
  });
});
