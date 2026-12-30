import { useEffect, useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { isOnShelf } from "./timelineInboxModel";
import {
  connectTimelineSessionsStream,
  type AgentSessionFilters,
  getTimelineCardAnchor,
  type TimelineSessionCard,
  type TimelineSessionsListResponse,
  type TimelineSessionDelta,
} from "@/shared/api/agents";
import {
  noteTimelineFrameArrival,
  recordTimelineStreamSkew,
  type TimelinePaintView,
} from "./timelinePaintBeacon";

// Query data is immutable. An unchanged row keeps its parsed sort key.
const anchors = new WeakMap<TimelineSessionCard, number>();
function sessionAnchorMillis(card: TimelineSessionCard): number {
  const cached = anchors.get(card);
  if (cached !== undefined) return cached;
  // The server pages by the same time: Done keeps a long-idle row in the list.
  const ms = Math.max(
    Date.parse(getTimelineCardAnchor(card)),
    Date.parse(card.head.session_state?.done_at ?? "") || 0,
  );
  anchors.set(card, ms);
  return ms;
}

function sessionCommitSeq(card: TimelineSessionCard): number {
  const seq = card.head.session_state?.commit_seq;
  return typeof seq === "number" && Number.isFinite(seq) ? seq : 0;
}

function patchTimeline(
  current: TimelineSessionsListResponse,
  delta: TimelineSessionDelta,
  limit: number | undefined,
): TimelineSessionsListResponse {
  // Each server diff lists a thread at most once. Remove departed rows
  // and replace changed ones before applying the history limit once.
  const removed = new Set(delta.removed.map((row) => row.thread_id));
  const incoming = new Map(delta.upserts.map((card) => [card.thread_id, card]));
  const kept = current.sessions.filter((card) => {
    if (removed.has(card.thread_id)) return false;
    const update = incoming.get(card.thread_id);
    if (!update) return true;
    const seq = sessionCommitSeq(update);
    if (seq > 0 && seq < sessionCommitSeq(card)) {
      incoming.delete(card.thread_id);
      return true;
    }
    return false;
  });
  if (!incoming.size && !removed.size) return current;

  // Single upserts used to prepend, so later updates win equal-anchor ties.
  let sessions = [...incoming.values()].reverse().concat(kept);
  const total = delta.total ?? current.total + sessions.length - current.sessions.length;
  if (incoming.size) {
    sessions.sort((a, b) => sessionAnchorMillis(b) - sessionAnchorMillis(a));
    const pinned: TimelineSessionCard[] = [];
    const history: TimelineSessionCard[] = [];
    for (const card of sessions) {
      (isOnShelf(card) ? pinned : history).push(card);
    }
    // Quiet open work must survive even if it alone exceeds the limit.
    const room = limit === undefined ? history.length : Math.max(0, limit - pinned.length);
    sessions = pinned.concat(history.slice(0, room));
  }
  return {
    sessions,
    total: Math.max(total, sessions.length),
    has_real_sessions: delta.has_real_sessions ?? current.has_real_sessions,
  };
}

export interface UseTimelineSessionStreamOptions {
  enabled?: boolean;
  /** The view that paints this list; its paint latency is beaconed (timelinePaintBeacon.ts). */
  paintView?: TimelinePaintView;
}

export function useTimelineSessionStream(
  filters: AgentSessionFilters,
  options: UseTimelineSessionStreamOptions = {},
) {
  const queryClient = useQueryClient();
  const enabled = options.enabled !== false && typeof EventSource !== "undefined";
  const [status, setStatus] = useState<{ filters: AgentSessionFilters; live: boolean }>();
  const paintView = options.paintView;

  useEffect(() => {
    if (!enabled || typeof EventSource === "undefined") {
      setStatus(undefined);
      return;
    }

    const queryKey = ["agent-sessions", filters] as const;
    // Structural sharing keeps the old reference for a frame that changes
    // nothing, and that frame must not wait as a paint for some later commit.
    const applyToList = (delta: TimelineSessionDelta) => {
      if (disposed) return;
      const before = queryClient.getQueryData<TimelineSessionsListResponse>(queryKey);
      if (!before) return;
      const next = patchTimeline(before, delta, filters.limit);
      if (next === before) return;
      const changed = queryClient.setQueryData(queryKey, next) !== before;
      if (paintView && changed) {
        noteTimelineFrameArrival(paintView, {
          sessionId: delta.removed[0]?.session_id ?? delta.upserts[0]?.head.id ?? null,
          serverNowMs: delta.server_now_ms,
        });
      }
    };

    // Headers and heartbeats do not establish a baseline. Bound the wait
    // from construction, even when the transport never opens.
    let disposed = false;
    let live = false;
    let timer: number;
    const deadline = (ms: number) => {
      window.clearTimeout(timer);
      timer = window.setTimeout(() => {
        live = false;
        setStatus({ filters, live: false });
        void queryClient.invalidateQueries({ queryKey, exact: true });
      }, ms);
    };
    deadline(3000);
    const disconnect = connectTimelineSessionsStream(
      filters,
      {
        onConnected: (data) => {
          recordTimelineStreamSkew(data.server_now_ms);
          if (live) { live = false; deadline(3000); }
        },
        onError: () => {
          if (live) { live = false; deadline(3000); }
        },
        onHeartbeat: () => { if (live) deadline(45000); },
        onSnapshot: (snapshot) => {
          if (disposed) return;
          live = true;
          deadline(45000);
          // Stop a slow fallback read before installing the complete window.
          void queryClient.cancelQueries({ queryKey, exact: true });
          queryClient.setQueryData(queryKey, snapshot);
          setStatus({ filters, live: true });
        },
        onDelta: applyToList,
        onSessionUpsert: (event) => applyToList({ ...event, removed: [], upserts: [event.session] }),
        onSessionRemove: (event) => applyToList({ ...event, removed: [event], upserts: [] }),
      },
    );
    return () => {
      disposed = true;
      window.clearTimeout(timer);
      disconnect();
    };
  }, [enabled, filters, queryClient, paintView]);
  if (!enabled) return "disabled";
  if (status?.filters !== filters) return "waiting";
  return status.live ? "live" : "fallback";
}
