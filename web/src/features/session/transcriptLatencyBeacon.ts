/**
 * Transcript latency beacon: the browser's end of a live row's trip from the
 * provider's write to paint (server side:
 * runtime-host/crates/longhouse-runtime/src/transcript_latency.rs).
 *
 * Every ingest wake frame carries `trace`, the ingest timing of the envelope
 * it announces (`{}` when that envelope was not traced). This module notes
 * the frame's arrival, the pushed rows' arrival, the React commit that first
 * holds the frame's transcript revision and the paint after that commit, all
 * on this tab's monotonic clock, and posts them with the trace. It also sends the median network round trip of its own recent
 * posts (minus the server's X-Longhouse-Server-Ms), which the server halves to estimate the frame's trip from server to browser.
 *
 * Nothing here blocks rendering: a few timestamps per wake, one post per
 * painted commit, failures ignored.
 */

import { buildUrl } from "@/shared/api/base";
import type { SessionWorkspaceStreamChange } from "@/shared/api/agents";

interface PendingRow {
  sessionId: string;
  revision: number;
  trace: Record<string, number | null>;
  serverFanoutAtMs: number | null;
  frameServerNowMs: number | null;
  wakeAt: number;
  deltaAt: number | null;
  /** How the rows arrived: with the wake, in a pushed delta, or read (null until known). */
  via: "wake" | "delta" | null;
  /** Why they did not come with the wake: the wake's rows_skipped, or the page's own check. */
  reason: string | null;
}

const MAX_PENDING = 16;
const RTT_SAMPLES = 5;
/**
 * The server's bounds (`transcript_latency_handler` in
 * runtime-host/crates/longhouse-runtime/src/routes_utility/telemetry.rs): one
 * field past them rejects the whole batch. A longer wait is sent at the bound.
 */
const MAX_HOP_MS = 600_000;
const MAX_RTT_MS = 60_000;
const hop = (ms: number) => Math.min(MAX_HOP_MS, Math.max(0, ms));

let pending: PendingRow[] = [];
const roundTrips: number[] = [];

function visible(): boolean {
  return typeof document === "undefined" || !document.hidden;
}

/**
 * An ingest wake frame arrived. Replayed frames and frames without `trace`
 * (servers before it was always sent) are ignored, and so is a frame whose
 * revision the page already holds: nothing new will paint.
 */
export function noteTranscriptWake(
  sessionId: string,
  frame: SessionWorkspaceStreamChange,
  heldRevision: number | null,
): void {
  if (!visible() || frame.replayed || frame.change_kind !== "ingest") return;
  if (!frame.trace || typeof frame.transcript_revision !== "number") return;
  if (heldRevision !== null && heldRevision >= frame.transcript_revision)
    return;
  pending.push({
    sessionId,
    revision: frame.transcript_revision,
    trace: frame.trace,
    serverFanoutAtMs: frame.server_fanout_at_ms ?? null,
    frameServerNowMs: frame.server_now_ms ?? null,
    wakeAt: performance.now(),
    deltaAt: null,
    via: null,
    reason: frame.rows ? null : (frame.rows_skipped ?? null),
  });
  if (pending.length > MAX_PENDING) pending = pending.slice(-MAX_PENDING);
}

/** Pushed rows (from a wake, or a projection delta after one) were applied to the held transcript. */
export function noteTranscriptDelta(
  sessionId: string,
  revision: number | null | undefined,
  via: "wake" | "delta" = "delta",
): void {
  const now = performance.now();
  for (const row of pending) {
    if (row.sessionId !== sessionId || row.deltaAt !== null) continue;
    if (typeof revision === "number" && revision < row.revision) continue;
    row.deltaAt = now;
    row.via = via;
  }
}

/**
 * Rows a wake carried wait for a revision the page does not hold yet. Until
 * they are applied or read, that is why they are late; a later fallback
 * (`client:gap`, `client:read_first`) replaces it. A read can paint them
 * before the hook learns which, and then this is the reason sent.
 */
export const WAITING_REASON = "client:waiting";

/** The page could not use a wake's rows and reads them: say why, for the rows waiting on it. */
export function noteTranscriptFallback(
  sessionId: string,
  revision: number,
  reason: string,
): void {
  for (const row of pending) {
    if (row.sessionId !== sessionId || row.deltaAt !== null) continue;
    if (row.reason !== null && row.reason !== WAITING_REASON) continue;
    if (row.revision > revision) continue;
    row.reason = reason;
  }
}

/**
 * A render committed the transcript at `heldRevision`. Rows it covers are
 * timed to the paint after this commit. Call from a layout effect.
 */
export function noteTranscriptCommit(
  sessionId: string,
  heldRevision: number | null,
): void {
  pending = pending.filter((row) => row.sessionId === sessionId);
  if (heldRevision === null || pending.length === 0) return;
  const ready = pending.filter((row) => row.revision <= heldRevision);
  if (ready.length === 0) return;
  pending = pending.filter((row) => row.revision > heldRevision);
  const committedAt = performance.now();
  if (typeof window === "undefined") return;
  // rAF runs before this frame's paint; a task queued from it runs after.
  window.requestAnimationFrame(() =>
    window.setTimeout(() => {
      if (!visible()) return;
      send(ready, committedAt, performance.now());
    }, 0),
  );
}

function medianRoundTrip(): number | null {
  if (roundTrips.length === 0) return null;
  const sorted = [...roundTrips].sort((a, b) => a - b);
  return sorted[Math.floor(sorted.length / 2)];
}

function send(
  rows: PendingRow[],
  committedAt: number,
  paintedAt: number,
): void {
  const rtt = medianRoundTrip();
  const body = JSON.stringify({
    surface: "web",
    rtt_ms: rtt !== null && rtt <= MAX_RTT_MS ? rtt : null,
    samples: rows.map((row) => {
      const via = row.deltaAt !== null && row.deltaAt <= committedAt ? (row.via ?? "delta") : "http";
      // Only a pushed delta has a wake-to-delta time: rows that came with the
      // wake itself would fill that histogram with zeros.
      const wakeToDelta = via === "delta" && row.deltaAt !== null ? row.deltaAt - row.wakeAt : null;
      return {
        session_id: row.sessionId,
        trace: row.trace,
        server_fanout_at_ms: row.serverFanoutAtMs,
        frame_server_now_ms: row.frameServerNowMs,
        wake_to_delta_ms: wakeToDelta !== null && wakeToDelta <= MAX_HOP_MS ? Math.max(0, wakeToDelta) : null,
        wake_to_rows_ms: hop(committedAt - row.wakeAt),
        commit_to_paint_ms: hop(paintedAt - committedAt),
        via,
        reason: row.reason ?? undefined,
      };
    }),
  });
  const startedAt = performance.now();
  try {
    void fetch(buildUrl("/telemetry/transcript-latency"), {
      method: "POST",
      body,
      keepalive: true,
      headers: { "Content-Type": "application/json" },
    })
      .then((response) => {
        if (!response.ok) return;
        // The server's own time is not network: take it out.
        const serverMs = Number(response.headers.get("X-Longhouse-Server-Ms"));
        const elapsed = performance.now() - startedAt;
        roundTrips.push(
          Math.max(0, elapsed - (Number.isFinite(serverMs) ? serverMs : 0)),
        );
        if (roundTrips.length > RTT_SAMPLES) roundTrips.shift();
      })
      .catch(() => undefined);
  } catch {
    // Best effort.
  }
}

/** Test seam: forget pending rows and round trips. */
export function resetTranscriptLatencyBeacon(): void {
  pending = [];
  roundTrips.length = 0;
}
