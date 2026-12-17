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

const TERMINAL_TURN_STATES = new Set(["completed", "failed", "cancelled"]);

/**
 * A user's input whose row can still change: in delivery, or its turn still
 * running (the server's `changing_inputs_off_page` rule). A pushed tail delta
 * cannot carry one it does not reach, so reads start above it.
 */
export function isChangingInput(item: ProjectionItem): boolean {
  const input = item.kind === "input" ? item.input : null;
  if (!input || (input.origin ?? "user") !== "user") return false;
  const turnState = input.turn?.state;
  return input.status !== "delivered" || (turnState != null && !TERMINAL_TURN_STATES.has(turnState));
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
 * A read whose input rows are older than the held page's: both say when they
 * were read, and the read's is earlier. At one transcript revision its rows
 * match the held ones, so taking it would only move the inputs back (a send
 * a push showed delivered going back to queued).
 */
export function hasOlderInputs(
  held: AgentSessionProjectionResponse | undefined,
  fresh: AgentSessionProjectionResponse,
): boolean {
  const heldSeq = inputsSeqOf(held);
  const freshSeq = inputsSeqOf(fresh);
  return heldSeq !== null && freshSeq !== null && freshSeq < heldSeq;
}
