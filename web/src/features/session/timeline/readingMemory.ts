import type { TimelineItem } from "@/shared/session/model";

/**
 * Where the reader left each session in this tab, so coming back opens where
 * they were reading. Kept in memory only: a reload opens at the tail.
 *
 * - `atBottom`: they were following the tail when they left.
 * - `seenThrough`: the newest row time they had on screen while following the
 *   tail (ms). Rows after it arrived while they were away.
 * - `rowId`/`rowOffset`: the row at the top of the viewport and its distance
 *   from the viewport top, for a reader who had scrolled away from the tail.
 */
export interface ReadingMemory {
  atBottom: boolean;
  seenThrough: number | null;
  rowId: string | null;
  rowOffset: number;
}

const MAX_SESSIONS = 50;
const memories = new Map<string, ReadingMemory>();

export function recallReading(key: string): ReadingMemory | undefined {
  return memories.get(key);
}

export function rememberReading(key: string, memory: ReadingMemory): void {
  memories.delete(key);
  memories.set(key, memory);
  if (memories.size > MAX_SESSIONS) {
    const oldest = memories.keys().next().value;
    if (oldest !== undefined) memories.delete(oldest);
  }
}

/** Test hook. */
export function forgetAllReading(): void {
  memories.clear();
}

function parseTime(value: string | null | undefined): number | null {
  if (!value) return null;
  const ms = Date.parse(value);
  return Number.isFinite(ms) ? ms : null;
}

/** When a timeline item happened: its newest event for a group, else its own time. */
export function timelineItemTime(item: TimelineItem): number | null {
  switch (item.kind) {
    case "seam":
      return parseTime(item.seam.timestamp);
    case "action":
      return parseTime(item.action.timestamp);
    case "tool":
      return parseTime(item.interaction.resultEvent?.timestamp ?? item.interaction.timestamp);
    case "activity_group": {
      const last = item.group.interactions[item.group.interactions.length - 1];
      return parseTime(last?.resultEvent?.timestamp ?? last?.timestamp ?? item.group.timestamp);
    }
    default:
      return parseTime(item.event.timestamp);
  }
}

/** The newest item time among the last items (rows are in time order). */
export function newestItemTime(items: readonly TimelineItem[]): number | null {
  let newest: number | null = null;
  for (let i = items.length - 1, seen = 0; i >= 0 && seen < 32; i -= 1, seen += 1) {
    const t = timelineItemTime(items[i]);
    if (t !== null && (newest === null || t > newest)) newest = t;
  }
  return newest;
}

/**
 * What arrived after `seenThrough`: the index of the first newer item, and the
 * index of the user message that opened its turn (at or before it), or null.
 */
export function unseenStart(
  items: readonly TimelineItem[],
  seenThrough: number | null,
): { first: number; turnStart: number | null } | null {
  if (seenThrough === null) return null;
  let first = -1;
  for (let i = items.length - 1; i >= 0; i -= 1) {
    const t = timelineItemTime(items[i]);
    if (t === null) continue;
    if (t > seenThrough) first = i;
    else break;
  }
  if (first < 0) return null;
  for (let j = first; j >= 0; j -= 1) {
    const item = items[j];
    if (item.kind === "message" && item.event.role === "user") return { first, turnStart: j };
  }
  return { first, turnStart: null };
}
