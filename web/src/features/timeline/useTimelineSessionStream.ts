import { useEffect, useRef } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { isOnShelf } from "./timelineInboxModel";
import {
  connectTimelineSessionsStream,
  type AgentSessionFilters,
  getTimelineCardAnchor,
  type TimelineSessionCard,
  type TimelineSessionsListResponse,
  type TimelineSessionRemoveEvent,
  type TimelineSessionUpsertEvent,
} from "@/shared/api/agents";
import {
  noteTimelineFrameArrival,
  recordTimelineStreamSkew,
  type TimelinePaintView,
} from "./timelinePaintBeacon";

function sessionAnchorMillis(card: TimelineSessionCard): number {
  return new Date(getTimelineCardAnchor(card)).getTime();
}

function sessionCommitSeq(card: TimelineSessionCard): number {
  const seq = card.head.session_state?.commit_seq;
  return typeof seq === "number" && Number.isFinite(seq) ? seq : 0;
}

function sortSessionsByAnchor(sessions: TimelineSessionCard[]): TimelineSessionCard[] {
  // Precompute timestamps once per card (Schwartzian transform) instead of
  // calling `new Date(...)` O(N log N) times inside the sort comparator.
  return sessions
    .map((card) => ({ card, anchorMs: sessionAnchorMillis(card) }))
    .sort((a, b) => b.anchorMs - a.anchorMs)
    .map((entry) => entry.card);
}

function upsertTimelineSession(
  current: TimelineSessionsListResponse,
  event: TimelineSessionUpsertEvent,
  limit: number | undefined,
): TimelineSessionsListResponse {
  const existing = current.sessions.find((session) => session.thread_id === event.session.thread_id);
  if (existing) {
    const existingSeq = sessionCommitSeq(existing);
    const incomingSeq = sessionCommitSeq(event.session);
    // Rows never step backwards by commit_seq (matches iOS TimelineRowRevision).
    if (existingSeq > 0 && incomingSeq > 0 && incomingSeq < existingSeq) {
      return current;
    }
  }
  const sessions = sortSessionsByAnchor([
    event.session,
    ...current.sessions.filter((session) => session.thread_id !== event.session.thread_id),
  ]);
  // The cap is history's, never the Open section's. The server admits every
  // open session (including Console sessions not yet marked Done) by predicate,
  // so dropping whichever row has the oldest anchor would drop quiet open work.
  const pinned = sessions.filter((session) => isOnShelf(session));
  const rest = sessions.filter((session) => !isOnShelf(session));
  const next = [...pinned, ...(typeof limit === "number" ? rest.slice(0, Math.max(0, limit - pinned.length)) : rest)];
  // A frame from a targeted read carries no total. A row this list did not
  // hold is one more session; keeping the old total showed "Showing 5 of 4
  // sessions" (2026-12-09).
  const total = event.total ?? current.total + (existing ? 0 : 1);

  return {
    sessions: next,
    total: Math.max(total, next.length),
    has_real_sessions: event.has_real_sessions ?? current.has_real_sessions,
  };
}

function removeTimelineSession(
  current: TimelineSessionsListResponse,
  event: TimelineSessionRemoveEvent,
): TimelineSessionsListResponse {
  const sessions = current.sessions.filter((session) => session.thread_id !== event.thread_id);
  const removed = sessions.length < current.sessions.length;
  const total = event.total ?? Math.max(0, current.total - (removed ? 1 : 0));
  return {
    total: Math.max(total, sessions.length),
    has_real_sessions: event.has_real_sessions ?? current.has_real_sessions,
    sessions,
  };
}

export interface UseTimelineSessionStreamOptions {
  enabled?: boolean;
  skipInitialReplay?: boolean;
  /** The view that paints this list; its paint latency is beaconed (timelinePaintBeacon.ts). */
  paintView?: TimelinePaintView;
}

export function useTimelineSessionStream(
  filters: AgentSessionFilters,
  options: UseTimelineSessionStreamOptions = {},
) {
  const queryClient = useQueryClient();
  const streamEpochRef = useRef<string | null>(null);
  const enabled = options.enabled !== false;
  const skipInitialReplay = options.skipInitialReplay === true;
  const skipInitialReplayRef = useRef(skipInitialReplay);
  skipInitialReplayRef.current = skipInitialReplay;
  const paintView = options.paintView;

  useEffect(() => {
    if (!enabled || typeof EventSource === "undefined") {
      return;
    }

    const queryKey = ["agent-sessions", filters] as const;
    // Patch the cached list; true when the list the view renders changed.
    // Structural sharing keeps the old reference for a frame that changes
    // nothing, and that frame must not wait as a paint for some later commit.
    const applyToList = (patch: (current: TimelineSessionsListResponse) => TimelineSessionsListResponse): boolean => {
      const before = queryClient.getQueryData<TimelineSessionsListResponse>(queryKey);
      if (!before) return false;
      return queryClient.setQueryData<TimelineSessionsListResponse>(queryKey, (current) => (current ? patch(current) : current)) !== before;
    };

    return connectTimelineSessionsStream(
      filters,
      {
        onConnected: (data) => {
          recordTimelineStreamSkew(data.server_now_ms);
          const previousEpoch = streamEpochRef.current;
          const nextEpoch = data.stream_epoch ?? null;
          streamEpochRef.current = nextEpoch;
          if (previousEpoch && nextEpoch && previousEpoch !== nextEpoch) {
            void queryClient.invalidateQueries({
              queryKey: ["agent-sessions", filters],
            });
          }
        },
        onReconnected: () => {
          // Frames sent while the stream was down are gone, and a reconnect in
          // the same epoch replays nothing the list can rely on.
          void queryClient.invalidateQueries({ queryKey: ["agent-sessions", filters] });
        },
        onSessionUpsert: (event) => {
          const changed = applyToList((current) => upsertTimelineSession(current, event, filters.limit));
          if (paintView && changed) {
            noteTimelineFrameArrival(paintView, { sessionId: event.session.head.id, serverNowMs: event.server_now_ms });
          }
        },
        onSessionRemove: (event) => {
          const changed = applyToList((current) => removeTimelineSession(current, event));
          if (paintView && changed) {
            noteTimelineFrameArrival(paintView, { sessionId: event.session_id ?? null, serverNowMs: event.server_now_ms });
          }
        },
      },
      { skipInitialReplay: skipInitialReplayRef.current },
    );
  }, [enabled, filters, queryClient, paintView]);
}
