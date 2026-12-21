import type { TimelineItem } from "./types";

/**
 * Shared reading memory and semantic return-landing rule for web and the iOS
 * transcript embed.
 *
 * Where the reader left a session:
 * - `atBottom`: they were following the tail when they left.
 * - `seenThrough`: newest saved row time (ms) they saw while following the
 *   tail. Rows after it arrived while they were away. Live previews never
 *   advance it, so returning after a streaming turn ends still lands at the
 *   start of the reply.
 * - `rowId`/`rowOffset`: row identity (DOM id on web, reconciler key on iOS)
 *   and its distance from the viewport top while scrolled away from the tail.
 *
 * One module owns both the state contract and the landing picker so web and
 * iOS cannot drift:
 * - Left scrolled away from the tail: restore that exact row and offset.
 * - Left at the tail and newer rows arrived: land on the user prompt that
 *   opened the turn when the start of the answer (or first unseen work row)
 *   still fits comfortably below it; otherwise land at the start of the
 *   answer (preferring `final_answer` over `commentary`), or the first unseen
 *   row when no prose reply arrived yet.
 * - Cold open (no memory) on a finished, unread turn: apply the same
 *   prompt-vs-answer rule to the last turn instead of jumping to its sign-off.
 * - Nothing new arrived while at the tail: stay at the tail.
 */
export interface ReadingMemory {
  atBottom: boolean;
  seenThrough: number | null;
  rowId: string | null;
  rowOffset: number;
}

/** Normalized row metadata both web (`TimelineItem`) and iOS (`TranscriptItem`) provide. */
export interface ReadingRow {
  /** Lookup key passed to `measureTop` and returned in `ReturnTarget`. */
  key: string;
  /** True for a user-authored prompt that opens a turn. */
  isPrompt: boolean;
  /** True for a non-empty assistant prose reply (excluding tool/reasoning/error rows). */
  isReply: boolean;
  /** Assistant phase when known (`commentary` | `final_answer` | null). */
  phase?: string | null;
  /** Newest saved event timestamp (ms) belonging to this row, or null when undated / live. */
  timestampMs: number | null;
}

export interface ReturnRange {
  first: number;
  turnStart: number | null;
  answer: number | null;
}

export type ReturnReason = "restore" | "turn_start" | "answer_start" | "first_unseen";

export interface ReturnTarget {
  key: string;
  gap: number;
  reason: ReturnReason;
}

export type ReturnPlacement =
  | { kind: "none" }
  | { kind: "wait" }
  | { kind: "place"; target: ReturnTarget };

export interface ReturnContext {
  memory?: ReadingMemory | null;
  initialUnread?: boolean;
  isRunning?: boolean;
  activityState?: string | null;
  activeCallCount?: number | null;
  /** True once the fresh server tail has arrived (not just a cached snapshot), so an empty unseen range disarms return immediately. */
  settled?: boolean;
  reset?: boolean;
  sessionKey?: string | null;
}

/**
 * Shared prompt predicate matching both web and the iOS transcript embed:
 * synthetic background wake notices and Longhouse control notices carried on
 * role="user" events are notifications, not turn-opening prompts.
 */
export function isReadingPromptEvent(event: {
  role?: string | null;
  input_origin?: { origin?: string | null } | null;
}): boolean {
  if (event.role !== "user") return false;
  const origin = event.input_origin?.origin;
  return origin !== "wake" && origin !== "longhouse";
}

export const READING_MEMORY_MAX_SESSIONS = 50;
/** How long after opening a remembered session catch-up rows may still place the reader. */
export const RETURN_WINDOW_MS = 8_000;
/** Space left above the row a return opens at. */
export const RETURN_TOP_GAP = 12;
/** Max distance (as a fraction of viewport height) from turn start to answer/work start to keep both in view. */
export const TURN_CONTEXT_VIEWPORT_FRACTION = 0.7;

const memories = new Map<string, ReadingMemory>();

export function recallReading(key: string): ReadingMemory | undefined {
  return memories.get(key);
}

export function rememberReading(key: string, memory: ReadingMemory): void {
  memories.delete(key);
  memories.set(key, memory);
  if (memories.size > READING_MEMORY_MAX_SESSIONS) {
    const oldest = memories.keys().next().value;
    if (oldest !== undefined) memories.delete(oldest);
  }
}

/** Test hook. */
export function forgetAllReading(): void {
  memories.clear();
}

/** Validate untrusted JSON (bridge or UserDefaults) into a `ReadingMemory`. */
export function parseReadingMemory(value: unknown): ReadingMemory | null {
  if (value === null || value === undefined) return null;
  let obj: unknown = value;
  if (typeof value === "string") {
    try {
      obj = JSON.parse(value);
    } catch {
      return null;
    }
  }
  if (!obj || typeof obj !== "object" || Array.isArray(obj)) return null;
  const rec = obj as Record<string, unknown>;
  if (typeof rec.atBottom !== "boolean") return null;
  const seenThrough =
    rec.seenThrough === null || rec.seenThrough === undefined
      ? null
      : typeof rec.seenThrough === "number" && Number.isFinite(rec.seenThrough)
        ? rec.seenThrough
        : null;
  const rowId =
    rec.rowId === null || rec.rowId === undefined
      ? null
      : typeof rec.rowId === "string" && rec.rowId.length > 0
        ? rec.rowId
        : null;
  const rowOffset =
    typeof rec.rowOffset === "number" && Number.isFinite(rec.rowOffset) ? rec.rowOffset : 0;
  return { atBottom: rec.atBottom, seenThrough, rowId, rowOffset };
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

/** The newest timestamp among the trailing rows (rows are in time order). */
export function newestTime(times: readonly (number | null)[]): number | null {
  let newest: number | null = null;
  for (let i = times.length - 1, seen = 0; i >= 0 && seen < 32; i -= 1, seen += 1) {
    const t = times[i];
    if (t !== null && (newest === null || t > newest)) newest = t;
  }
  return newest;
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
 * Pick the best saved reply row starting at `fromIndex`, preferring
 * `final_answer` over `commentary` and stopping at the next turn prompt so
 * multiple unseen turns open on the first unseen turn rather than skipping
 * ahead to a later turn's answer. Undated/live preview rows are ignored.
 */
function findAnswerIndex(rows: readonly ReadingRow[], fromIndex: number): number | null {
  let firstReply: number | null = null;
  let firstCommentary: number | null = null;
  for (let i = fromIndex; i < rows.length; i += 1) {
    const row = rows[i];
    if (i > fromIndex && row.isPrompt) break;
    if (!row.isReply || row.timestampMs === null) continue;
    if (row.phase === "final_answer") return i;
    if (row.phase === "commentary") {
      if (firstCommentary === null) firstCommentary = i;
    } else if (firstReply === null) {
      firstReply = i;
    }
  }
  return firstReply ?? firstCommentary;
}

function findTurnStartBefore(rows: readonly ReadingRow[], index: number): number | null {
  for (let j = index; j >= 0; j -= 1) {
    if (rows[j].isPrompt) return j;
  }
  return null;
}

/**
 * What arrived after `seenThrough`: the first newer row, the user prompt that
 * opened its turn, and the assistant reply to start reading from (preferring
 * `final_answer` when tagged).
 */
export function unseenRange(
  rows: readonly ReadingRow[],
  seenThrough: number | null,
): ReturnRange | null {
  if (seenThrough === null) return null;
  let first = -1;
  for (let i = rows.length - 1; i >= 0; i -= 1) {
    const t = rows[i].timestampMs;
    if (t === null) continue;
    if (t > seenThrough) first = i;
    else break;
  }
  if (first < 0) return null;
  const turnStart = findTurnStartBefore(rows, first);
  const answer = findAnswerIndex(rows, first);
  return { first, turnStart, answer };
}

/**
 * The latest turn for a cold open of an unread finished session: the last user
 * prompt and the reply that follows it (or the trailing reply if no prompt is
 * in the loaded window).
 */
export function lastTurnRange(rows: readonly ReadingRow[]): ReturnRange | null {
  if (rows.length === 0) return null;
  const turnStart = findTurnStartBefore(rows, rows.length - 1);
  const searchFrom = turnStart !== null ? turnStart + 1 : 0;
  const answer = findAnswerIndex(rows, searchFrom);
  if (turnStart === null && answer === null) return null;
  const first = turnStart ?? answer!;
  return { first, turnStart, answer };
}

function pickAnchorFromRange(
  rows: readonly ReadingRow[],
  range: ReturnRange,
  measureTop: (key: string) => number | null,
  viewportHeight: number,
): ReturnPlacement {
  const answerRow = range.answer !== null ? rows[range.answer] : null;
  const firstRow = rows[range.first];
  const answerTop = answerRow ? measureTop(answerRow.key) : null;
  const primaryRow = answerTop !== null && answerRow ? answerRow : firstRow;
  const primaryTop = answerTop !== null ? answerTop : measureTop(firstRow.key);
  if (primaryTop === null) return { kind: "wait" };

  if (range.turnStart !== null) {
    const turnRow = rows[range.turnStart];
    const turnTop = measureTop(turnRow.key);
    if (
      turnTop !== null &&
      primaryTop - turnTop <= viewportHeight * TURN_CONTEXT_VIEWPORT_FRACTION
    ) {
      return {
        kind: "place",
        target: { key: turnRow.key, gap: RETURN_TOP_GAP, reason: "turn_start" },
      };
    }
  }

  const reason: ReturnReason =
    answerRow !== null && primaryRow === answerRow ? "answer_start" : "first_unseen";
  return { kind: "place", target: { key: primaryRow.key, gap: RETURN_TOP_GAP, reason } };
}

/**
 * Decide where (if anywhere) a returning or cold-opening reader should land.
 *
 * Returns:
 * - `none`: do not move the reader and stop waiting.
 * - `wait`: expected rows are not drawn yet; keep waiting until `expired`.
 * - `place`: scroll `target.key` to `target.gap` px below the viewport top.
 */
export function resolveReturnPlacement(options: {
  memory: ReadingMemory | null | undefined;
  expired: boolean;
  settled?: boolean;
  initialUnread: boolean;
  isRunning: boolean;
  rows: readonly ReadingRow[];
  measureTop: (key: string) => number | null;
  viewportHeight: number;
}): ReturnPlacement {
  const { memory, expired, settled = false, initialUnread, isRunning, rows, measureTop, viewportHeight } = options;

  if (memory && !memory.atBottom) {
    if (!memory.rowId) return { kind: "none" };
    if (measureTop(memory.rowId) !== null) {
      return {
        kind: "place",
        target: { key: memory.rowId, gap: memory.rowOffset, reason: "restore" },
      };
    }
    return expired ? { kind: "none" } : { kind: "wait" };
  }

  if (expired) return { kind: "none" };
  if (rows.length === 0) {
    return memory || (initialUnread && !isRunning) ? { kind: "wait" } : { kind: "none" };
  }

  if (memory && memory.atBottom) {
    if (memory.seenThrough === null) return { kind: "none" };
    const range = unseenRange(rows, memory.seenThrough);
    if (!range) return settled ? { kind: "none" } : { kind: "wait" };
    return pickAnchorFromRange(rows, range, measureTop, viewportHeight);
  }

  if (!memory && initialUnread && !isRunning) {
    const range = lastTurnRange(rows);
    if (!range) return { kind: "wait" };
    return pickAnchorFromRange(rows, range, measureTop, viewportHeight);
  }

  return { kind: "none" };
}

/**
 * True when a session is actively executing or streaming a turn, so cold-opening
 * it should follow the live tail rather than anchor to an earlier message.
 */
export function isSessionRunningState(
  activityState: string | null | undefined,
  activeCallCount?: number | null,
): boolean {
  if ((activeCallCount ?? 0) > 0) return true;
  const activity = activityState?.toLowerCase();
  return activity === "thinking" || activity === "executing" || activity === "stalled";
}
