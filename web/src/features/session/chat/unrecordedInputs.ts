import type { QueuedInputSummary } from "@/shared/api/sessionChat";
import { parseUTC } from "@/shared/lib/dateUtils";
import type { TimelineItem } from "@/shared/session/model/types";
import { isLivePreviewTimelineItem } from "@/shared/session/model/timelineModel";

/**
 * A user send is shown exactly once: by its transcript row when the provider
 * recorded it, otherwise by its input row where the server put it. Which one
 * is decided from server facts alone (the request id the server stamps on a
 * row, the receipt's link), so every client that loads the session agrees.
 */

const TERMINAL_TURN_STATES = new Set(["completed", "failed", "cancelled"]);

/** Delivery is over: the receipt says delivered and no Console turn still runs on it. */
export function isSettledDelivery(row: QueuedInputSummary): boolean {
  if (row.status !== "delivered") return false;
  const turnState = row.turn?.state;
  return !turnState || TERMINAL_TURN_STATES.has(turnState);
}

/**
 * Handed to the provider, then its run failed before the input became a
 * transcript row: the agent never read it. Only meaningful for a receipt the
 * transcript does not show.
 */
export function failedBeforeRecorded(row: QueuedInputSummary): boolean {
  return row.status === "delivered" && row.turn?.state === "failed";
}

/** What the loaded transcript says about sends: which rows it holds, and up to when. */
export interface LoadedSends {
  /** Request ids the server stamped on loaded user rows of the head branch (`input_origin`). */
  requestIds: ReadonlySet<string>;
  /** Ids of the loaded user rows on the head branch. */
  eventIds: ReadonlySet<string>;
  /** The newest saved row's time (live previews excluded), or NaN when nothing is loaded. */
  newestMs: number;
}

function timeMs(value: string | null | undefined): number {
  return value ? parseUTC(value).getTime() : Number.NaN;
}

function itemTimeMs(item: TimelineItem): number {
  switch (item.kind) {
    case "message":
    case "reasoning":
    case "compaction":
    case "provider_notification":
      return timeMs(item.event.timestamp);
    case "tool":
      return timeMs(item.interaction.timestamp);
    case "activity_group":
      return timeMs(item.group.timestamp);
    default:
      return Number.NaN;
  }
}

export function loadedSends(items: readonly TimelineItem[] | null | undefined): LoadedSends {
  const requestIds = new Set<string>();
  const eventIds = new Set<string>();
  let newestMs = Number.NaN;
  for (const item of items ?? []) {
    const at = isLivePreviewTimelineItem(item) ? Number.NaN : itemTimeMs(item);
    if (Number.isFinite(at) && !(at <= newestMs)) newestMs = at;
    if (item.kind !== "message" || item.event.role !== "user" || item.event.is_head_branch === false) continue;
    eventIds.add(String(item.event.id));
    const requestId = item.event.input_origin?.client_request_id;
    if (requestId) requestIds.add(requestId);
  }
  return { requestIds, eventIds, newestMs };
}

/**
 * Whether the loaded transcript shows this send, so its own row must not: a
 * loaded row carries its request id or is its linked event, or its linked
 * event is no newer than the newest saved row this page has read (on an
 * older page, or drawn as something other than a user message, a slash
 * command's action row say). A send linked to an event newer than everything
 * read keeps its row until the read brings the event in, so the user's
 * message never blanks: a Stop-hook steer read by Claude after a reply saved
 * since it was sent (2026-12-08), or a link the receipt read shows before
 * the row's read lands.
 */
export function transcriptShowsSend(
  send: {
    client_request_id?: string | null;
    durable_event_id?: string | null;
    event_at?: string | null;
    created_at?: string | null;
  },
  loaded: LoadedSends,
): boolean {
  if (send.client_request_id && loaded.requestIds.has(send.client_request_id)) return true;
  if (!send.durable_event_id) return false;
  if (loaded.eventIds.has(send.durable_event_id)) return true;
  const at = timeMs(send.event_at ?? send.created_at);
  return Number.isFinite(at) && Number.isFinite(loaded.newestMs) && at <= loaded.newestMs;
}
