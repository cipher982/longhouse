/**
 * Timeline/rail stream -> paint latency beacon.
 *
 * When the timeline stream applies an upsert or remove that changed the cached
 * list, the frame's arrival is noted. The view that renders the list (the
 * rail, the Timeline page) reports each commit of its list data; the next
 * animation frame after that commit is the paint that shows the change. One
 * sample per commit, timed from the oldest arrival it shows (as the server's
 * push is timed from the earliest wake behind a frame):
 *
 * - arrival -> paint, on the client's monotonic clock alone;
 * - server write -> paint, from that frame's `server_now_ms` and the skew
 *   measured at stream connect (the approach renderBeacon.ts uses).
 *
 * Not paint latency, so never sampled:
 * - a frame that left the cache as it was (the stream hook notes only frames
 *   that changed it), which would otherwise wait for an unrelated commit;
 * - anything pending when the tab hides, and any paint scheduled before it
 *   hid: requestAnimationFrame pauses in background tabs, so the "paint"
 *   would measure the tab being away.
 *
 * Samples are batched and sent with sendBeacon to an endpoint that only
 * observes histograms.
 */

import { useEffect } from "react";
import { sendTimelinePaintBeacon, type TimelinePaintSample } from "@/shared/api/telemetry";

export type TimelinePaintView = "rail" | "timeline";

interface PendingArrival {
  sessionId: string | null;
  arrivedAt: number;
  serverNowMs: number | null;
}

const MAX_PENDING_PER_VIEW = 50;
// Backstop: an arrival no commit answered for this long was not painted by
// this view (it should not have been noted); it is not a paint latency.
const MAX_ARRIVAL_AGE_MS = 60_000;
const BATCH_SIZE = 20;
const FLUSH_DELAY_MS = 10_000;

const pending: Record<TimelinePaintView, PendingArrival[]> = { rail: [], timeline: [] };
let batch: TimelinePaintSample[] = [];
let flushTimer: ReturnType<typeof setTimeout> | null = null;
let skewMs = 0;
let unloadHookInstalled = false;
// Bumped each time the tab hides: a paint scheduled under an older value
// spanned a hidden stretch.
let visibilityEpoch = 0;

function isHidden(): boolean {
  return typeof document !== "undefined" && document.hidden;
}

/** Client minus server clock, from the stream's `connected` frame. */
export function recordTimelineStreamSkew(serverNowMs: number | undefined): void {
  if (typeof serverNowMs !== "number" || !Number.isFinite(serverNowMs)) return;
  skewMs = Date.now() - serverNowMs;
}

/** A stream frame changed the list this view renders. Call only when it did. */
export function noteTimelineFrameArrival(
  view: TimelinePaintView,
  frame: { sessionId?: string | null; serverNowMs?: number | null },
): void {
  if (isHidden()) return;
  installUnloadHook();
  const queue = pending[view];
  if (queue.length >= MAX_PENDING_PER_VIEW) queue.shift();
  queue.push({
    sessionId: frame.sessionId ?? null,
    arrivedAt: performance.now(),
    serverNowMs: typeof frame.serverNowMs === "number" ? frame.serverNowMs : null,
  });
}

function flushBatch(): void {
  if (flushTimer !== null) {
    clearTimeout(flushTimer);
    flushTimer = null;
  }
  if (batch.length === 0) return;
  const samples = batch;
  batch = [];
  sendTimelinePaintBeacon({ surface: "web", clock_skew_ms: Math.round(skewMs), samples });
}

function installUnloadHook(): void {
  if (unloadHookInstalled || typeof window === "undefined") return;
  unloadHookInstalled = true;
  window.addEventListener("pagehide", flushBatch);
  document.addEventListener("visibilitychange", () => {
    if (!document.hidden) return;
    visibilityEpoch += 1;
    pending.rail = [];
    pending.timeline = [];
    flushBatch();
  });
}

function enqueue(samples: TimelinePaintSample[]): void {
  installUnloadHook();
  batch.push(...samples);
  if (batch.length >= BATCH_SIZE) {
    flushBatch();
  } else if (flushTimer === null) {
    flushTimer = setTimeout(flushBatch, FLUSH_DELAY_MS);
  }
}

/** The view committed its list: one sample, from the oldest arrival it now shows to the next paint. */
export function markTimelineViewCommitted(view: TimelinePaintView): void {
  const arrivals = pending[view].splice(0);
  if (arrivals.length === 0 || typeof window === "undefined") return;
  const oldest = arrivals[0];
  const epoch = visibilityEpoch;
  // rAF runs before the next paint; the timeout after it runs once that
  // frame has been painted.
  window.requestAnimationFrame(() => {
    window.setTimeout(() => {
      if (isHidden() || epoch !== visibilityEpoch) return;
      const paintedAt = performance.now();
      if (paintedAt - oldest.arrivedAt > MAX_ARRIVAL_AGE_MS) return;
      enqueue([
        {
          view,
          session_id: oldest.sessionId,
          arrival_to_paint_ms: Math.max(0, Math.round((paintedAt - oldest.arrivedAt) * 10) / 10),
          server_now_ms: oldest.serverNowMs,
          painted_at_ms: Date.now(),
        },
      ]);
    }, 0);
  });
}

/** Call from the component that renders the list, with the list data it renders. */
export function useTimelinePaintCommit(view: TimelinePaintView, renderedData: unknown): void {
  useEffect(() => {
    markTimelineViewCommitted(view);
  }, [view, renderedData]);
}

export function resetTimelinePaintBeaconForTest(): void {
  pending.rail = [];
  pending.timeline = [];
  batch = [];
  if (flushTimer !== null) clearTimeout(flushTimer);
  flushTimer = null;
  skewMs = 0;
}

export function pendingTimelineArrivalsForTest(view: TimelinePaintView): number {
  return pending[view].length;
}
