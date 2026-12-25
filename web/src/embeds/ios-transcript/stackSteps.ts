// Everything the agent did between two messages is one row, as on the web
// (shared/session/model/workStretch.ts): it stands from the first thought or
// call and counts up in place, so nothing folds or unfolds around the reader.
import { thoughtProse } from "../../shared/session/model/thoughtProse";
import type { ToolCall, TranscriptItem } from "./types";

/** Row id to the stack it was drawn in, or null when it stood on its own. */
export type StepLayout = Map<string, string | null>;

function isStep(row: TranscriptItem): boolean {
  return row.kind === "reasoning" || row.kind === "activityGroup" || row.kind === "tool";
}

/** A background task reporting in joins work already under way; a wake starts a turn and stands alone. */
function joinsWork(row: TranscriptItem): boolean {
  return row.kind === "providerNotification" && Boolean(row.taskNotification) && row.wake !== true;
}

function callCount(row: TranscriptItem): number {
  if (row.kind === "activityGroup") return row.calls?.length ?? 0;
  return row.kind === "tool" ? 1 : 0;
}

/** The newest call still running, wherever it is grouped. */
function runningCall(rows: TranscriptItem[]): TranscriptItem | ToolCall | undefined {
  return rows
    .flatMap((row): Array<TranscriptItem | ToolCall> => (row.kind === "activityGroup" && row.calls ? row.calls : [row]))
    .filter((call) => call.status === "running")
    .at(-1);
}

/** What the agent is running now, else its newest thought, else the last thing it did. */
function hint(rows: TranscriptItem[]): string {
  const running = runningCall(rows);
  if (running) return running.toolIntent || running.subtitle || running.title || "";
  for (let i = rows.length - 1; i >= 0; i--) {
    if (rows[i].kind !== "reasoning") continue;
    const line = thoughtProse(rows[i].body || "").trim().split("\n")[0];
    if (line) return line;
  }
  const last = rows[rows.length - 1];
  // A group's subtitle is only its count; its title says what was done.
  if (last.kind === "activityGroup") return last.title || "";
  return last.toolIntent || last.subtitle || last.title || "";
}

/**
 * Unpack activity groups into individual tool rows inside a steps container so
 * expanding a work stretch takes 2 taps (stretch -> tool -> detail), matching
 * the web timeline.
 */
function flattenSteps(rows: TranscriptItem[]): TranscriptItem[] {
  const out: TranscriptItem[] = [];
  for (const row of rows) {
    if (row.kind === "activityGroup" && row.calls && row.calls.length > 0) {
      row.calls.forEach((call, index) => {
        const item: TranscriptItem = {
          id: call.id || `${row.id}:call:${index}`,
          kind: "tool",
          atMs: call.atMs,
          title: call.title || "Tool",
          subtitle: call.subtitle || "",
          status: call.status || "done",
          duration: call.duration,
          input: call.input,
          output: call.output,
          media: call.media,
          diff: call.diff,
          toolIntent: call.toolIntent,
          startedAtMs: call.startedAtMs,
          narrationTrail: row.narrationTrail,
          bodyCursors: call.bodyCursors ?? row.bodyCursors,
          bodyState: call.bodyState ?? row.bodyState,
        };
        if (call.rawInput) {
          item.calls = [{ title: "Raw enclosing wrapper", rawInput: call.rawInput }];
        }
        if (index === row.calls!.length - 1 && row.subagents?.length) {
          item.subagents = row.subagents;
          item.subagentSummary = row.subagentSummary;
        }
        out.push(item);
      });
    } else {
      out.push(row.turnEnd ? { ...row, turnEnd: null } : row);
    }
  }
  return out;
}

function stack(id: string, rows: TranscriptItem[]): TranscriptItem {
  const calls = rows.reduce((sum, row) => sum + callCount(row), 0);
  const count = calls || rows.length;
  const noun = calls ? "action" : "thought";
  const failed = rows.filter(
    (row) =>
      row.failurePreview ||
      row.status === "failed" ||
      row.status?.startsWith("exit ") ||
      (row.taskStream?.failed ?? 0) > 0 ||
      row.taskNotification?.status === "failed",
  ).length;
  const item: TranscriptItem = {
    id,
    kind: "steps",
    atMs: rows[0].atMs,
    title: `${count} ${noun}${count === 1 ? "" : "s"}`,
    subtitle: hint(rows),
    steps: flattenSteps(rows),
  };
  const isRunning = (call: TranscriptItem | ToolCall) => call.status === "running" || call.status === "still running";
  const running = rows.flatMap((row): Array<TranscriptItem | ToolCall> => (row.kind === "activityGroup" && row.calls ? row.calls : [row])).filter(isRunning).length;
  if (failed) item.status = `${failed} failed`;
  else if (running) item.status = `${running} running`;
  item.output = runningCall(rows)?.output;
  const last = rows[rows.length - 1];
  if (last.turnEnd) item.turnEnd = last.turnEnd;
  // The work stopped on this failure: nothing was said after it.
  if (last.turnEnd && last.failurePreview) item.failurePreview = last.failurePreview;
  return item;
}

/**
 * `previous` is the layout on screen, passed while the reader is away from the
 * bottom: a stack it holds keeps its id and its front, and history arriving
 * above it stacks on its own.
 *
 * When `inputTimes` is supplied, `rowTimes` carries the newest saved event
 * timestamp (ms) for each output row (for a `steps` row, the newest timestamp
 * across its folded rows).
 */
export function stackSteps(
  rows: TranscriptItem[],
  previous: StepLayout | null,
  inputTimes?: ReadonlyMap<string, number>,
): { items: TranscriptItem[]; layout: StepLayout; rowTimes: Map<string, number> } {
  const layout: StepLayout = new Map();
  const items: TranscriptItem[] = [];
  const rowTimes = new Map<string, number>();
  const firstHeld = previous ? rows.findIndex((row) => previous.has(row.id)) : -1;

  const emit = (run: TranscriptItem[]) => {
    if (run.length === 0) return;
    const held = run.find((row) => previous?.get(row.id));
    const id = (held && previous!.get(held.id)) || `steps:${run[0].id}`;
    let maxTime: number | null = null;
    for (const row of run) {
      layout.set(row.id, id);
      const t = inputTimes?.get(row.id);
      if (t !== undefined && (maxTime === null || t > maxTime)) maxTime = t;
    }
    if (maxTime !== null) rowTimes.set(id, maxTime);
    items.push(stack(id, run));
  };

  let start = 0;
  while (start < rows.length) {
    if (!isStep(rows[start])) {
      const row = rows[start];
      layout.set(row.id, null);
      const t = inputTimes?.get(row.id);
      if (t !== undefined) rowTimes.set(row.id, t);
      items.push(row);
      start += 1;
      continue;
    }
    let end = start;
    while (end < rows.length && (isStep(rows[end]) || joinsWork(rows[end]))) end += 1;
    const front = Math.min(Math.max(start, firstHeld), end);
    emit(rows.slice(start, front));
    emit(rows.slice(front, end));
    start = end;
  }
  return { items, layout, rowTimes };
}
