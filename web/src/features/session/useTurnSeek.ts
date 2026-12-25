import { useCallback, useEffect, useMemo, useState } from "react";
import type { AgentEventId } from "@/shared/api/agents";

interface TurnSeekOptions {
  /** Loaded transcript events. */
  events: ReadonlyArray<{ id: AgentEventId }>;
  /** Loads the transcript back to a row; false when the session does not have it. */
  reachEvent: (eventId: AgentEventId) => Promise<boolean>;
  /** Scrolls to the turn's row; false when the row is not in the DOM. */
  scrollToTurn: (eventId: AgentEventId) => boolean;
}

/**
 * Jump to a turn whether or not it is loaded: scroll now when its row exists,
 * otherwise load back to it, scroll, and forget the target.
 * The target lives here rather than in the URL, so it never keeps holding the
 * transcript's selection after it lands.
 */
export function useTurnSeek({
  events,
  reachEvent,
  scrollToTurn,
}: TurnSeekOptions): { seek: (eventId: AgentEventId) => void; seeking: AgentEventId | null } {
  const [target, setTarget] = useState<AgentEventId | null>(null);
  const loaded = useMemo(
    () => target != null && events.some((event) => String(event.id) === String(target)),
    [target, events],
  );

  useEffect(() => {
    if (target == null || !loaded) return;
    const frame = window.requestAnimationFrame(() => {
      scrollToTurn(target);
      setTarget(null);
    });
    return () => window.cancelAnimationFrame(frame);
  }, [target, loaded, scrollToTurn]);

  const seek = useCallback(
    (eventId: AgentEventId) => {
      if (scrollToTurn(eventId)) return;
      setTarget(eventId);
      const drop = () => setTarget((current) => (current === eventId ? null : current));
      // Not in the session (a rewind), or the read failed: nothing to land on.
      reachEvent(eventId).then((found) => found || drop(), drop);
    },
    [scrollToTurn, reachEvent],
  );
  return { seek, seeking: target };
}
