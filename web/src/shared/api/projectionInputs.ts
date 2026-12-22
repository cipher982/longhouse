import type { AgentSessionProjectionResponse } from "./agents";
import type { QueuedInputSummary } from "./sessionChat";

/**
 * Longhouse input rows in a projection (`inputs=rows`): the server places
 * each one among the transcript rows, and these keep held pages true to that
 * placement as they change.
 */

/** The identity of a Longhouse input row: its request id, or the server's ids for it. */
export function inputItemIdentity(input: QueuedInputSummary): string {
  return input.client_request_id || input.live_input_id || String(input.id ?? "");
}

type ProjectionItem = AgentSessionProjectionResponse["items"][number];

export function isInputItem(item: ProjectionItem): boolean {
  return item.kind === "input";
}

export function projectionItemKey(item: ProjectionItem): string {
  if (item.kind === "event" && item.event) return `event:${item.event.id}`;
  if (item.kind === "action" && item.action) return `action:${item.action.id}`;
  if (item.kind === "input" && item.input) return `input:${inputItemIdentity(item.input)}`;
  return `seam:${item.session_id}:${item.timestamp}`;
}

/**
 * Read pages oldest first. An updated event or action keeps its first slot.
 * Inputs can move when a turn starts, so leave their positions intact for
 * settleInputItems to pick the last one and discard echoed inputs.
 */
export function mergeProjectionPages(pages: readonly Pick<AgentSessionProjectionResponse, "items">[]): ProjectionItem[] {
  const rows: ProjectionItem[] = [];
  const positions = new Map<string, number>();
  for (const page of pages) {
    for (const item of page.items) {
      if (isInputItem(item)) {
        rows.push(item);
        continue;
      }
      const key = projectionItemKey(item);
      const at = positions.get(key);
      if (at === undefined) {
        positions.set(key, rows.length);
        rows.push(item);
      } else {
        rows[at] = item;
      }
    }
  }
  return rows;
}

const TERMINAL_TURN_STATES = new Set(["completed", "failed", "cancelled"]);

/**
 * An input whose row can still change (the server's `input_may_move`): a
 * steer the agent has not read, a user's input in delivery or whose turn still runs (its state shows), or a
 * wake or notice whose turn has not started (the server moves it to where
 * the turn starts). A read that does not reach one leaves it stale, so reads
 * start above it and held pages above the tail are read again for it.
 */
export function inputMayMove(item: ProjectionItem): boolean {
  const input = item.kind === "input" ? item.input : null;
  if (!input) return false;
  if (input.delivery === "waiting_for_agent") return true;
  const turnState = input.turn?.state;
  const running = turnState != null && !TERMINAL_TURN_STATES.has(turnState);
  if ((input.origin ?? "user") === "user") return input.status !== "delivered" || running;
  return running && !input.turn?.started_at;
}

/**
 * Input rows as the server placed them, kept true while held pages change by
 * appending: an input whose transcript row the page now holds (the row
 * carries its request id) is gone; an input held twice stands once, where
 * the later copy puts it (held rows come before the rows a newer read added,
 * older pages before the tail), since the server moves an input when its
 * turn starts; and an input waiting at the tail stays after every row, new
 * ones included.
 */
export function settleInputItems(items: ProjectionItem[]): ProjectionItem[] {
  if (!items.some(isInputItem)) return items;
  const echoed = new Set<string>();
  const lastAt = new Map<string, number>();
  items.forEach((item, index) => {
    const requestId = item.event?.input_origin?.client_request_id;
    if (requestId) echoed.add(requestId);
    if (isInputItem(item) && item.input) lastAt.set(inputItemIdentity(item.input), index);
  });
  const rows: ProjectionItem[] = [];
  const tail: ProjectionItem[] = [];
  items.forEach((item, index) => {
    if (!isInputItem(item)) {
      rows.push(item);
      return;
    }
    if (item.input && lastAt.get(inputItemIdentity(item.input)) !== index) return;
    const requestId = item.input?.client_request_id;
    if (requestId && echoed.has(requestId)) return;
    if (item.placement === "tail") tail.push(item);
    else rows.push(item);
  });
  const settled = [...rows, ...tail];
  return settled.length === items.length && settled.every((item, index) => item === items[index]) ? items : settled;
}

/** The input rows of a page, as served, to tell whether a read changed them. */
export function inputSignature(items: ProjectionItem[]): string {
  return JSON.stringify(items.filter(isInputItem).map((item) => [item.placement ?? null, item.input ?? null]));
}

/** The catalog commit a page's input rows were read at, or null when unknown. */
export function inputsSeqOf(page: AgentSessionProjectionResponse | undefined): number | null {
  const value = page?.inputs_seq;
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

/**
 * A read whose input rows may be older than the held page's: the held page
 * says when its rows were read, and the read is earlier or does not say. At
 * one transcript revision its rows match the held ones, so taking it could
 * only move the inputs back (a send a push showed delivered going back to
 * queued). The server stamps every input-row read it serves.
 */
export function hasOlderInputs(
  held: AgentSessionProjectionResponse | undefined,
  fresh: AgentSessionProjectionResponse,
): boolean {
  const heldSeq = inputsSeqOf(held);
  const freshSeq = inputsSeqOf(fresh);
  return heldSeq !== null && (freshSeq === null || freshSeq < heldSeq);
}
