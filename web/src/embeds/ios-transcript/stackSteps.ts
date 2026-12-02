// Stacks the thoughts and calls between messages into one row each, so a phone
// shows the messages. Which rows are stacked only changes while the page
// follows the bottom: a reader never has a row fold or unfold around them.
import { thoughtProse } from "../../shared/session/model/thoughtProse";
import type { TranscriptItem } from "./types";

/** Fewer rows than this are not worth a stack. */
const MIN_STACK = 2;
/** Steps of the run still in progress that stay visible under its stack. */
const LIVE_STEPS = 2;

/** Row id to the stack it was drawn in, or null when it stood on its own. */
export type StepLayout = Map<string, string | null>;

/** `passed`: a message follows, so a call still marked running is background work. */
function isStep(row: TranscriptItem, passed: boolean): boolean {
  if (row.kind === "reasoning" || row.kind === "activityGroup" || row.kind === "tool") {
    return !row.subagents?.length && (row.status !== "running" || passed);
  }
  return false;
}

function callCount(row: TranscriptItem): number {
  if (row.kind === "activityGroup") return row.calls?.length ?? 0;
  return row.kind === "tool" ? 1 : 0;
}

function hint(rows: TranscriptItem[]): string {
  for (let i = rows.length - 1; i >= 0; i--) {
    if (rows[i].kind !== "reasoning") continue;
    const line = thoughtProse(rows[i].body || "").trim().split("\n")[0];
    if (line) return line;
  }
  const last = rows[rows.length - 1];
  return last.toolIntent || last.subtitle || last.title || "";
}

function stack(id: string, rows: TranscriptItem[]): TranscriptItem {
  const calls = rows.reduce((sum, row) => sum + callCount(row), 0);
  const count = calls || rows.length;
  const noun = calls ? "step" : "thought";
  const failed = rows.filter((row) => row.failurePreview || row.status === "failed" || row.status?.startsWith("exit ")).length;
  const item: TranscriptItem = {
    id,
    kind: "steps",
    title: `${count} ${noun}${count === 1 ? "" : "s"}`,
    subtitle: hint(rows),
    steps: rows.map((row) => (row.turnEnd ? { ...row, turnEnd: null } : row)),
  };
  const running = rows.filter((row) => row.status === "running").length;
  if (failed) item.status = `${failed} failed`;
  else if (running) item.status = `${running} running`;
  const turnEnd = rows[rows.length - 1].turnEnd;
  if (turnEnd) item.turnEnd = turnEnd;
  return item;
}

/**
 * `previous` is the layout on screen, passed while the reader is away from the
 * bottom: rows it holds keep their place, rows newer than it stand alone, and
 * only history above it is stacked afresh.
 */
export function stackSteps(rows: TranscriptItem[], previous: StepLayout | null): { items: TranscriptItem[]; layout: StepLayout } {
  const layout: StepLayout = new Map();
  let lastMessage = rows.length - 1;
  while (lastMessage >= 0 && !(rows[lastMessage].kind === "message" && rows[lastMessage].role === "assistant")) lastMessage -= 1;
  const items: TranscriptItem[] = [];
  const firstHeld = previous ? rows.findIndex((row) => previous.has(row.id)) : -1;

  const emit = (run: TranscriptItem[], stackId: string | null) => {
    if (stackId === null) {
      for (const row of run) {
        layout.set(row.id, null);
        items.push(row);
      }
      return;
    }
    for (const row of run) layout.set(row.id, stackId);
    items.push(stack(stackId, run));
  };
  const emitFresh = (run: TranscriptItem[]) => emit(run, run.length >= MIN_STACK ? `steps:${run[0].id}` : null);

  let start = 0;
  while (start < rows.length) {
    if (!isStep(rows[start], start < lastMessage)) {
      emit([rows[start]], null);
      start += 1;
      continue;
    }
    let end = start;
    while (end < rows.length && isStep(rows[end], end < lastMessage)) end += 1;
    const run = rows.slice(start, end);
    if (previous && firstHeld >= 0) {
      // Split where the layout on screen splits.
      let from = 0;
      while (from < run.length) {
        const fresh = start + from < firstHeld;
        const key = fresh ? undefined : previous.get(run[from].id) ?? null;
        let to = from;
        while (
          to < run.length &&
          start + to < firstHeld === fresh &&
          (fresh || (previous.get(run[to].id) ?? null) === key)
        ) {
          to += 1;
        }
        const piece = run.slice(from, to);
        if (key === undefined) emitFresh(piece);
        else emit(piece, key);
        from = to;
      }
    } else {
      // The run in progress keeps its newest steps in view.
      const keep = end === rows.length ? LIVE_STEPS : 0;
      const folded = run.slice(0, Math.max(0, run.length - keep));
      if (folded.length >= MIN_STACK) {
        emitFresh(folded);
        emit(run.slice(folded.length), null);
      } else {
        emit(run, null);
      }
    }
    start = end;
  }
  return { items, layout };
}
