import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const sent = vi.hoisted(() => ({ batches: [] as unknown[] }));

vi.mock("@/shared/api/telemetry", () => ({
  sendTimelinePaintBeacon: (batch: unknown) => sent.batches.push(batch),
}));

import {
  markTimelineViewCommitted,
  noteTimelineFrameArrival,
  recordTimelineStreamSkew,
  resetTimelinePaintBeaconForTest,
} from "../timelinePaintBeacon";

function setHidden(hidden: boolean) {
  Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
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

  it("keeps views apart and batches twenty samples into one beacon", () => {
    for (let index = 0; index < 20; index += 1) noteTimelineFrameArrival("timeline", { sessionId: `t-${index}` });
    noteTimelineFrameArrival("rail", { sessionId: "rail-only" });
    markTimelineViewCommitted("timeline");
    flushFrames();
    expect(sent.batches).toHaveLength(1);
    const samples = (sent.batches[0] as { samples: Array<{ view: string }> }).samples;
    expect(samples).toHaveLength(20);
    expect(new Set(samples.map((sample) => sample.view))).toEqual(new Set(["timeline"]));
  });
});
