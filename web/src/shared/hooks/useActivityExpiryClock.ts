import { localDeadlineMs } from "@/shared/lib/dateUtils";
import { useEffect, useMemo, useState } from "react";
import type { TimelineSessionCard } from "@/shared/api/agents";

// Re-render a beat after the deadline so `now > valid_until` holds on the tick.
const EXPIRY_SLACK_MS = 50;

function earliestFutureDeadlineMs(windows: readonly (string | null | undefined)[], nowMs: number): number | null {
  let earliest: number | null = null;
  for (const validUntil of windows) {
    if (!validUntil) continue;
    const deadline = localDeadlineMs(validUntil);
    if (Number.isNaN(deadline) || deadline <= nowMs) continue;
    if (earliest === null || deadline < earliest) earliest = deadline;
  }
  return earliest;
}

/**
 * A clock that ticks when the earliest activity or delegation window among
 * `cards` expires, so a working flame goes out when its evidence does instead
 * of at the next minute tick. Silence cannot be pushed: the server stops
 * re-asserting work and the reader's clock retires the claim at `valid_until`.
 *
 * Returns a timestamp; combine with a wall clock as `Math.max(wall, expiry)`.
 */
export function useActivityExpiryClock(cards: readonly TimelineSessionCard[] | undefined): number {
  const windows = useMemo(() => (cards ?? []).flatMap(card => {
    const state = card.head?.session_state;
    return [state?.presentation?.signal?.valid_until, state?.activity?.valid_until, state?.delegation?.valid_until];
  }), [cards]);
  return useExpiryClock(windows);
}

export function useExpiryClock(windows: readonly (string | null | undefined)[]): number {
  const [tickMs, setTickMs] = useState(() => Date.now());
  const deadline = useMemo(() => earliestFutureDeadlineMs(windows, Date.now()), [windows, tickMs]); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    if (deadline === null) return;
    const timer = window.setTimeout(() => setTickMs(Date.now()), Math.min(2_147_483_647, Math.max(0, deadline - Date.now()) + EXPIRY_SLACK_MS));
    return () => window.clearTimeout(timer);
  }, [deadline, tickMs]);

  return tickMs;
}
