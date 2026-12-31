/**
 * The agents a turn started, as a list under the line that says what the parent
 * is on: which of them it shows, what each row says, and when the list ends.
 * The web page (AgentBranches.tsx) and the phone's (agents.ts) draw it.
 */
import { instantMs } from "@/shared/lib/dateUtils";
import type { AgentTail } from "./agentTail";

/** With more agents at work than this, each gets one line and no tail. */
const TAILS_SHOWN = 3;
/** A wide fan-out may not push the conversation off the screen. */
export const ROWS_SHOWN = 6;

export function normalizeAgentStatus(raw: string | null | undefined) {
  switch (raw?.trim().toLowerCase()) {
    case "queued": return "queued";
    case "running": return "running";
    case "waiting": case "paused": return "waiting";
    case "blocked": return "blocked";
    case "cancelled": case "canceled": case "aborted": case "stopped": case "killed": return "cancelled";
    case "starting": return "starting";
    case "idle": return "idle";
    case "failed": case "error": return "failed";
    case "completed": case "finished": case "done": return "done";
    default: return "unknown";
  }
}

export type AgentStatus = ReturnType<typeof normalizeAgentStatus>;

export function hasEnded(status: AgentStatus) {
  return status === "failed" || status === "cancelled" || status === "done";
}

export interface Worker {
  key: string;
  sessionId?: string | null;
  /** The provider's own id for it, normalized. */
  nativeId?: string | null;
  title: string;
  depth: number;
  status: AgentStatus;
  /** What it is doing now, while it is active. */
  step?: string | null;
  startedAt?: string | null;
  /** How long a finished one took. */
  durationMs?: number | null;
  /** Tool calls it has made. */
  calls?: number | null;
  /** What its own work it stopped to wait for, counted by kind. */
  waitingOn?: Record<string, number> | null;
  /** The last thing it wrote. */
  lastWords?: string | null;
}

export function isActiveWorker(worker: Worker) {
  return isActiveStatus(worker.status);
}

export function isActiveStatus(status: AgentStatus) {
  return ["queued", "running", "waiting", "starting", "blocked"].includes(status);
}

/** An agent this turn started that is back. */
export function isBackThisTurn(worker: Worker, turnStartMs: number | null): boolean {
  return turnStartMs !== null && hasEnded(worker.status) && instantMs(worker.startedAt) >= turnStartMs;
}

/** Oldest first, each with the agents it started right under it. */
export function inLaunchOrder(workers: readonly Worker[]): Worker[] {
  const families: Worker[][] = [];
  for (const worker of workers) {
    if (worker.depth > 0 && families.length > 0) families[families.length - 1].push(worker);
    else families.push([worker]);
  }
  const startOf = ([first]: Worker[]) => instantMs(first.startedAt) || Number.MAX_SAFE_INTEGER;
  return families.sort((left, right) => startOf(left) - startOf(right)).flat();
}

/**
 * Which rows a wide fan-out shows, by key. A row keeps its place while its
 * agent works; with no room for another, one that is back gives its place to
 * the next agent still working, so nothing moves and the list is mostly live.
 */
export function pickRows(shown: readonly string[], workers: readonly Worker[], most: number): string[] {
  const byKey = new Map(workers.map((worker) => [worker.key, worker] as const));
  const rows = shown.filter((key) => byKey.has(key)).slice(0, most);
  const waiting = workers.filter((worker) => !rows.includes(worker.key));
  const working = waiting.filter(isActiveWorker);
  while (rows.length < most && working.length > 0) rows.push(working.shift()!.key);
  for (let at = 0; at < rows.length && working.length > 0; at += 1) {
    if (!isActiveWorker(byKey.get(rows[at])!)) rows[at] = working.shift()!.key;
  }
  const back = waiting.filter((worker) => !isActiveWorker(worker));
  return [...rows, ...back.slice(0, most - rows.length).map((worker) => worker.key)];
}

/** "waiting on a command": what an agent that stopped is waiting for, from its own transcript. */
export function waitWords(waitingOn: Worker["waitingOn"]): string | null {
  const kinds = Object.entries(waitingOn ?? {}).filter(([, count]) => count > 0);
  if (kinds.length === 0) return null;
  const noun = { shell: "command", timer: "timer", subagent: "subagent" }[kinds.length === 1 ? kinds[0][0] : ""] ?? "task";
  const count = kinds.reduce((sum, [, n]) => sum + n, 0);
  return count === 1 ? `waiting on a ${noun}` : `waiting on ${count} ${noun}s`;
}

/** What its mark shows. */
export function agentState(worker: Worker, hasBegun: boolean): string {
  switch (worker.status) {
    case "running": {
      // Its own command runs on: that is work. A timer is not.
      const kinds = Object.keys(worker.waitingOn ?? {});
      if (kinds.length > 0 && kinds.every((kind) => kind === "timer")) return "waiting";
      return hasBegun ? "working" : "starting";
    }
    case "queued": case "idle": return "starting";
    default: return worker.status;
  }
}

export function agentWords(worker: Worker, state: string): string | null {
  switch (state) {
    case "working": return waitWords(worker.waitingOn);
    case "waiting": return waitWords(worker.waitingOn) ?? "waiting";
    case "starting": return worker.status === "queued" ? "queued" : "starting";
    case "done": return "reported back";
    case "cancelled": return "stopped";
    case "unknown": return "no recent update";
    default: return state;
  }
}

/** What it does right now, in one line. */
export function agentStep(worker: Worker, tail: AgentTail): string | null {
  if (!isActiveWorker(worker)) return tail.report?.text ?? worker.lastWords ?? null;
  const call = tail.calls.at(-1);
  return (call && (call.line.text ?? call.line.command ?? call.line.name)) || worker.step || tail.said?.text || null;
}

/** What a list of agents remembers from the first one at work until it is gone. */
export interface AgentWave {
  /** Every agent it has listed. */
  listed: Set<string>;
  /** Those whose tail it opened, and of these the ones it closed again. */
  opened: Set<string>;
  closed: Set<string>;
  isCrowd: boolean;
  rows: string[];
  showsAll: boolean;
  /** All are back and the agent that started them rests: only their room is left. */
  hasRested: boolean;
}

export interface AgentList {
  wave: AgentWave | null;
  /** Every agent of the wave, in launch order. */
  listed: Worker[];
  working: number;
}

/**
 * The wave with the roster as it is now: a new one when agents start after the
 * last was over, none while there is nothing to show.
 */
export function advanceWave(last: AgentWave | null, workers: readonly Worker[], turnStartMs: number | null, isAtRest: boolean): AgentList {
  const ordered = inLaunchOrder(workers);
  const working = ordered.filter(isActiveWorker).length;
  const wave: AgentWave | null =
    working > 0 && (!last || last.hasRested)
      ? { listed: new Set(), opened: new Set(), closed: new Set(), isCrowd: false, rows: [], showsAll: false, hasRested: false }
      : last;
  if (!wave) return { wave, listed: [], working };
  if (working === 0 && isAtRest) wave.hasRested = true;
  // Once a crowd, one to its end: tails never open and close with the count.
  wave.isCrowd ||= working > TAILS_SHOWN;
  const listed: Worker[] = [];
  for (const worker of ordered) {
    const isActive = isActiveWorker(worker);
    if (isActive || (working > 0 && isBackThisTurn(worker, turnStartMs))) wave.listed.add(worker.key);
    if (!wave.listed.has(worker.key)) continue;
    listed.push(worker);
    if (!isActive || wave.isCrowd) continue;
    wave.opened.add(worker.key);
    wave.closed.delete(worker.key);
  }
  // One more row costs what the line that hides it would.
  wave.rows = pickRows(wave.rows, listed, wave.showsAll || listed.length <= ROWS_SHOWN + 1 ? listed.length : ROWS_SHOWN);
  return { wave, listed, working };
}

/**
 * Whether its tail shows, and whether that only waits for the room to be
 * needed. A tail with nothing drawn while it worked (`wasDrawn`) has no height
 * to put an answer in: that agent's line says it.
 */
export function tailState(wave: AgentWave, worker: Worker, wasDrawn: boolean): { isOpen: boolean; isClosing: boolean } {
  const isOpen = wave.opened.has(worker.key) && !wave.closed.has(worker.key);
  const isClosing = isOpen && (wave.isCrowd || !isActiveWorker(worker));
  return isClosing && !wasDrawn ? { isOpen: false, isClosing: false } : { isOpen, isClosing };
}

/** The line that stands for the agents not shown: "2 more working · 3 reported back". */
export function hiddenWords(wave: AgentWave, listed: readonly Worker[]): string | null {
  const hidden = listed.filter((worker) => !wave.rows.includes(worker.key));
  const working = hidden.filter(isActiveWorker).length;
  return [working > 0 ? `${working} more working` : null, hidden.length > working ? `${hidden.length - working} reported back` : null].filter(Boolean).join(" · ") || null;
}
