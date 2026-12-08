import type { QueuedInputSummary } from "@/shared/api/sessionChat";
import { parseUTC } from "@/shared/lib/dateUtils";
import type { TimelineItem } from "@/shared/session/model/types";
import { isLivePreviewTimelineItem } from "@/shared/session/model/timelineModel";

/**
 * A delivered user send or steer is shown exactly once: by its transcript row
 * when the provider recorded it, otherwise by its server receipt at the time
 * it was sent. Which one is decided from server facts alone (the receipt's
 * link and the ids the server stamps on a row), so every client that loads the
 * session agrees. Text is never compared: the server's linker owns that for
 * the providers that cannot carry an id.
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
export interface LoadedTranscript {
  /** Ids of the loaded user rows on the head branch. */
  eventIds: ReadonlySet<string>;
  /** Request ids the server stamped on loaded user rows (`input_origin`). */
  requestIds: ReadonlySet<string>;
  /** The newest saved row's time (live previews excluded), or NaN when nothing is loaded. */
  newestMs: number;
  /** The newest loaded user row's time on the head branch, or NaN when none is loaded. */
  newestUserMs: number;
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

export function loadedTranscript(items: readonly TimelineItem[] | null | undefined): LoadedTranscript {
  const eventIds = new Set<string>();
  const requestIds = new Set<string>();
  let newestMs = Number.NaN;
  let newestUserMs = Number.NaN;
  for (const item of items ?? []) {
    const at = isLivePreviewTimelineItem(item) ? Number.NaN : itemTimeMs(item);
    if (Number.isFinite(at) && !(at <= newestMs)) newestMs = at;
    if (item.kind !== "message" || item.event.role !== "user" || item.event.is_head_branch === false) continue;
    if (Number.isFinite(at) && !(at <= newestUserMs)) newestUserMs = at;
    eventIds.add(String(item.event.id));
    const requestId = item.event.input_origin?.client_request_id;
    if (requestId) requestIds.add(requestId);
  }
  return { eventIds, requestIds, newestMs, newestUserMs };
}

/**
 * Whether the transcript shows this send, so its own row must not: a loaded
 * row is its linked event or carries its request id, or its linked event is
 * no newer than the newest saved row this page has read (on an older page, or
 * drawn as something other than a user message, a slash command's action row
 * say). A linked event newer than everything read has not reached this page
 * yet, so the send's row stays until it does: the Stop-hook steer sent at
 * 14:43:18 and read by Claude at 14:43:21, after a reply saved at 14:43:20
 * (2026-12-08). A receipt linked before the server recorded event times is
 * judged by when it was sent.
 */
export function transcriptShowsSend(
  send: {
    client_request_id?: string | null;
    durable_event_id?: string | null;
    event_at?: string | null;
    created_at?: string | null;
  },
  loaded: LoadedTranscript,
): boolean {
  if (send.client_request_id && loaded.requestIds.has(send.client_request_id)) return true;
  if (!send.durable_event_id) return false;
  if (loaded.eventIds.has(send.durable_event_id)) return true;
  const at = timeMs(send.event_at ?? send.created_at);
  return Number.isFinite(at) && Number.isFinite(loaded.newestMs) && at <= loaded.newestMs;
}

/**
 * The page has read a saved row newer than this send. Until it has, a
 * delivered send with no event may still get one, so it is not yet placed
 * at its send time among the transcript rows.
 */
export function sentBeforeNewestRow(send: QueuedInputSummary, loaded: LoadedTranscript): boolean {
  const at = timeMs(send.created_at);
  return Number.isFinite(at) && Number.isFinite(loaded.newestMs) && at <= loaded.newestMs;
}

/**
 * A delivered steer whose row has not been written yet. Claude reads a steer
 * at its next tool boundary or at its Stop hook, so the row lands later in the
 * turn it was sent into, after rows saved since it was sent: it waits at the
 * bottom while that turn runs. The turn is over once the session stops or a
 * newer user row starts another; then the steer stands at its send time.
 */
export function steerAwaitingRow(send: QueuedInputSummary, loaded: LoadedTranscript, sessionRunning: boolean): boolean {
  if (!sessionRunning || send.intent !== "steer" || send.durable_event_id) return false;
  const at = timeMs(send.created_at);
  return Number.isFinite(at) && !(at < loaded.newestUserMs);
}
