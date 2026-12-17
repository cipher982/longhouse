import type { QueuedInputSummary } from "@/shared/api/sessionChat";
import type { TimelineItem } from "@/shared/session/model/types";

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

/** Request ids the server stamped on the loaded user rows of the head branch (`input_origin`). */
export function echoedRequestIds(items: readonly TimelineItem[] | null | undefined): ReadonlySet<string> {
  const requestIds = new Set<string>();
  for (const item of items ?? []) {
    if (item.kind !== "message" || item.event.role !== "user" || item.event.is_head_branch === false) continue;
    const requestId = item.event.input_origin?.client_request_id;
    if (requestId) requestIds.add(requestId);
  }
  return requestIds;
}
