import type { AgentSessionProjectionItem } from "@/shared/api/agents";

/**
 * A session's transcript as this client holds it: one window of rows, from
 * some row to the newest, exactly as the server last answered. Nothing here or
 * above it sorts, merges, places or corrects rows. To move the window, ask the
 * server (`sync.ts`) with what is held, and replace the window with the answer.
 */
export interface TranscriptRow {
  /** Equal hashes are the same row showing the same thing. */
  hash: string;
  item: AgentSessionProjectionItem;
}

export interface TranscriptWindow {
  sessionId: string;
  rows: readonly TranscriptRow[];
  /** Where the window starts, for the next ask. Null while no row is saved. */
  start: string | null;
  hasOlder: boolean;
  /** Rows in the whole session, and those on rewound branches. */
  total: number;
  abandonedEvents: number;
  revision: number;
  /** The reader opened it past the newest rows, so it is not cut back to them. */
  expanded: boolean;
  /** A copy from this device's disk, not yet confirmed by the server. */
  saved?: true;
}

/** `POST /sessions/{id}/transcript`. */
export interface TranscriptAsk {
  start?: string;
  limit?: number;
  extend?: number;
  reach?: string;
  have?: string;
  branch_mode?: "head" | "all";
}

export type TranscriptAnswerRow =
  | { keep: [from: number, count: number] }
  | { hash: string; item: AgentSessionProjectionItem };

export interface TranscriptAnswer {
  session_id: string;
  rows: TranscriptAnswerRow[];
  start?: string | null;
  has_older: boolean;
  total: number;
  abandoned_events: number;
  transcript_revision: number;
}

/** What the reader wants beyond the rows held. */
export interface TranscriptWants {
  /** Open the window this many rows farther back. */
  extend?: number;
  /** Open it far enough back to hold this row. */
  reach?: string | null;
}

/**
 * The most rows kept while the reader only follows the newest ones. A session
 * left open for days, or a disk copy from last week, stays this size.
 */
export const FOLLOWED_ROWS = 600;

/** Rows a window opens with: a few desktop screens, so a first scroll up meets text. */
const OPENING_ROWS = 200;

export function askFor(
  held: TranscriptWindow | undefined,
  { extend = 0, reach = null }: TranscriptWants,
  branch_mode: "head" | "all",
  /** A window that shows only this many of the newest rows, and never more. */
  most?: number,
): TranscriptAsk {
  const ask: TranscriptAsk = { branch_mode };
  if (reach) ask.reach = reach;
  if (!held) return { ...ask, limit: most ?? OPENING_ROWS };
  ask.have = held.rows.map((row) => row.hash).join("");
  if (held.start === null) return ask;
  ask.start = held.start;
  if (extend > 0) ask.extend = extend;
  else if (!reach && !held.expanded) ask.limit = most ?? FOLLOWED_ROWS;
  return ask;
}

/** The window the server answered with. `held` is the one the ask was made from. */
export function applyAnswer(
  held: TranscriptWindow | undefined,
  answer: TranscriptAnswer,
  { extend = 0, reach = null }: TranscriptWants = {},
): TranscriptWindow {
  const before = held?.rows ?? [];
  const rows: TranscriptRow[] = [];
  for (const row of answer.rows) {
    if ("keep" in row) {
      const [from, count] = row.keep;
      if (from + count > before.length) throw new Error("transcript answer names rows this window does not hold");
      for (let at = from; at < from + count; at += 1) rows.push(before[at]);
    } else {
      rows.push({ hash: row.hash, item: row.item });
    }
  }
  const same = rows.length === before.length && rows.every((row, at) => row === before[at]);
  return {
    sessionId: answer.session_id,
    rows: same ? before : rows,
    start: answer.start ?? null,
    hasOlder: answer.has_older,
    total: answer.total,
    abandonedEvents: answer.abandoned_events,
    revision: answer.transcript_revision,
    // Rows opened farther back belonged to the session asked about.
    expanded: Boolean(reach) || (held?.sessionId === answer.session_id && (held.expanded || extend > 0)),
  };
}

const EXTEND_ROWS = 200;
const EXTEND_DENSE_ROWS = 1000;

/**
 * How many rows farther back to open. Tool calls and their results fold into a
 * few short work rows, so a window that starts with mostly tool rows adds
 * little height and a reader scrolling up would outrun page after page of it.
 */
export function extendBy(window: TranscriptWindow): number {
  const top = window.rows.slice(0, EXTEND_ROWS);
  const tools = top.filter(({ item }) => item.event && (item.event.tool_name || item.event.role === "tool")).length;
  return top.length > 0 && tools / top.length >= 0.6 ? EXTEND_DENSE_ROWS : EXTEND_ROWS;
}

/** The newest `most` rows of a window, starting at a saved row, for the disk copy. */
export function newestRows(window: TranscriptWindow, most: number): TranscriptWindow {
  if (window.rows.length <= most) return window;
  let from = window.rows.length - most;
  while (from < window.rows.length && !window.rows[from].item.event?.cursor) from += 1;
  const rows = window.rows.slice(from);
  return { ...window, rows, start: rows[0]?.item.event?.cursor ?? null, hasOlder: true };
}
