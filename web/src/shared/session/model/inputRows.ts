import type { AgentSessionProjectionItem } from "@/shared/api/agents";
import type { QueuedInputSummary } from "@/shared/api/index";
import type { TimelineItem } from "./types";

/**
 * A Longhouse input (a send, steer, follow-up, wake or notice) the transcript
 * does not show yet, where the server placed it. The server decides which
 * inputs are rows and where each one stands; the page draws them there.
 */
export interface InputRow {
  input: QueuedInputSummary;
  /** `anchored`: after `after`. `tail`: below every row, live ones included. */
  placement: "anchored" | "tail";
  /** Index (in `TranscriptOrder`) of the transcript row it follows; -1 before every row. */
  after: number;
}

/** The identity of a Longhouse input row: its request id, or the server's ids for it. */
export function inputItemIdentity(input: QueuedInputSummary): string {
  return input.client_request_id || input.live_input_id || String(input.id ?? "");
}

/** Each loaded transcript row's place in the server's order, by event id (`action:<id>` for actions). */
export type TranscriptOrder = ReadonlyMap<string, number>;

export interface SplitProjection {
  /** The transcript rows, without inputs. */
  items: AgentSessionProjectionItem[];
  inputRows: InputRow[];
  order: TranscriptOrder;
}

function orderKey(item: AgentSessionProjectionItem): string | null {
  if (item.kind === "event" && item.event) return String(item.event.id);
  if (item.kind === "action" && item.action) return `action:${item.action.id}`;
  return null;
}

/** Splits the loaded projection into transcript rows and the input rows among them. */
export function splitInputRows(items: AgentSessionProjectionItem[]): SplitProjection {
  if (!items.some((item) => item.kind === "input")) {
    const order = new Map<string, number>();
    items.forEach((item, index) => {
      const key = orderKey(item);
      if (key !== null) order.set(key, index);
    });
    return { items, inputRows: [], order };
  }
  const transcript: AgentSessionProjectionItem[] = [];
  const inputRows: InputRow[] = [];
  const order = new Map<string, number>();
  for (const item of items) {
    if (item.kind === "input") {
      if (item.input) {
        inputRows.push({
          input: item.input,
          placement: item.placement === "tail" ? "tail" : "anchored",
          after: transcript.length - 1,
        });
      }
      continue;
    }
    const key = orderKey(item);
    if (key !== null) order.set(key, transcript.length);
    transcript.push(item);
  }
  return { items: transcript, inputRows, order };
}

/** The ids of the transcript rows a timeline item draws. */
function timelineItemOrderKeys(item: TimelineItem): string[] {
  switch (item.kind) {
    case "message":
    case "reasoning":
      return [String(item.event.id)];
    case "compaction":
      return [String(item.event.id), ...(item.parts ?? []).map((part) => String(part.id))];
    case "provider_notification":
      return [String(item.event.id), ...(item.stream ?? []).map((event) => String(event.id))];
    case "tool":
      return [
        String(item.interaction.anchorId),
        ...(item.interaction.callEvent ? [String(item.interaction.callEvent.id)] : []),
        ...(item.interaction.resultEvent ? [String(item.interaction.resultEvent.id)] : []),
      ];
    case "activity_group":
      return item.group.interactions.flatMap((interaction) => [
        String(interaction.anchorId),
        ...(interaction.callEvent ? [String(interaction.callEvent.id)] : []),
        ...(interaction.resultEvent ? [String(interaction.resultEvent.id)] : []),
      ]);
    case "action":
      return [`action:${item.action.action.id}`];
    case "seam":
      return [];
  }
}

/**
 * Where an anchored input goes among the drawn rows: the index of the first
 * saved row the server put after it. A row the order does not know (a seam)
 * takes the place of the row before it; live rows come after every saved
 * row, so an input that follows the last saved row stands above them.
 */
export function anchoredIndex(
  after: number,
  items: readonly TimelineItem[],
  livePreviewStart: number,
  order: TranscriptOrder,
): number {
  for (let index = 0; index < livePreviewStart; index++) {
    let first = Number.POSITIVE_INFINITY;
    for (const key of timelineItemOrderKeys(items[index])) {
      const at = order.get(key);
      if (at !== undefined && at < first) first = at;
    }
    if (Number.isFinite(first) && first > after) return index;
  }
  return livePreviewStart;
}
