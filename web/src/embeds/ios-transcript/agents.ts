// The agents a turn started, each on a branch under the live line with what it
// thinks and does right now (the web's AgentBranches.tsx). Which rows show and
// what they say is shared (agentWave.ts, agentTail.ts), and so is the room the
// list takes (agentListRoom.ts); this draws them for a phone.
import { escapeHtml } from "./escape";
import type { AgentList, AgentView, LiveRow, TranscriptProjection } from "./types";
import { formatRunningElapsed, isStaleRunningStart } from "./toolCards";
import { formatTurnDuration } from "../../shared/session/model/formatters";
import { agentTailOf, NO_TAIL, type AgentTail } from "../../shared/session/model/agentTail";
import { advanceWave, agentState, agentStep, agentWords, hiddenWords, isActiveWorker, ROWS_SHOWN, tailState, type AgentWave, type Worker } from "../../shared/session/model/agentWave";
import { settleAgentList, type ListRoom } from "../../shared/transcript/agentListRoom";
import { parseUTC } from "../../shared/lib/dateUtils";

/** Calls a phone's tail holds under a thought, and without one. */
const CALLS_UNDER_THOUGHT = 2;
const CALLS_ALONE = 4;

let wave: AgentWave | null = null;
let room: ListRoom | null = null;
/** The tallest each tail has been: it never shrinks by itself. */
let grown = new Map<string, number>();
/** The newest call and thought drawn of each agent: only what is new moves. */
let drawn = new Map<string, string>();

export function resetAgents(): void {
  wave = null;
  room = null;
  grown = new Map();
  drawn = new Map();
}

function viewOf(worker: Worker, tail: AgentTail, current: AgentWave): AgentView {
  const { isOpen, isClosing } = tailState(current, worker, (grown.get(worker.key) ?? 0) > 0);
  const isActive = isActiveWorker(worker);
  const state = agentState(worker, Boolean(worker.calls || worker.step || tail.calls.length > 0 || tail.said));
  const hasTail = Boolean(tail.said || tail.report || tail.calls.length > 0);
  const said = isOpen ? (isActive ? tail.said : (tail.report ?? tail.said)) : null;
  const startedMs = isActive && worker.startedAt ? parseUTC(worker.startedAt).getTime() : null;
  return {
    key: worker.key,
    sessionId: worker.sessionId ?? null,
    title: worker.title,
    depth: Math.min(4, worker.depth),
    state,
    words: agentWords(worker, state),
    step: isOpen && hasTail ? null : agentStep(worker, tail),
    startedMs,
    took: !isActive && worker.durationMs ? formatTurnDuration(worker.durationMs) : null,
    isOpen: isOpen && hasTail,
    isClosing,
    said: said && { kind: said.kind, title: said.title, text: said.text },
    // An answer takes the calls' place too.
    calls: isOpen && said?.kind !== "report"
      ? tail.calls.slice(-(said ? CALLS_UNDER_THOUGHT : CALLS_ALONE)).map((call) => ({
          key: call.key,
          name: call.line.name,
          text: call.line.text ?? call.line.command ?? "",
          isCommand: call.line.text === null && call.line.command !== null,
          tone: isActive ? call.tone : "ok",
          outcome: call.tone === "running" ? null : call.outcome,
          startedMs: isActive && call.tone === "running" ? call.startedMs : null,
        }))
      : [],
  };
}

/** The list as it stands, for the live row to draw. Called once per render. */
export function agentList(live: LiveRow, { work, agentTails }: TranscriptProjection): AgentList | null {
  const turnStartMs = work?.turnStartedAt ? parseUTC(work.turnStartedAt).getTime() : null;
  const next = advanceWave(wave, work?.agents ?? [], turnStartMs, live.step === "rest");
  wave = next.wave;
  if (!wave) return null;
  const byKey = new Map(next.listed.map((worker) => [worker.key, worker] as const));
  return {
    rows: wave.rows.map((key, index) => {
      const worker = byKey.get(key)!;
      const rows = index <= ROWS_SHOWN && worker.sessionId ? agentTails?.[worker.sessionId] : undefined;
      return viewOf(worker, rows ? agentTailOf(rows) : NO_TAIL, wave!);
    }),
    more: hiddenWords(wave, next.listed),
    isOver: next.working === 0,
    hasRested: wave.hasRested,
  };
}

const MARK = {
  done: '<svg viewBox="0 0 14 14"><path d="M3 7.4 5.9 10.2 11 4.4"/></svg>',
  failed: '<svg viewBox="0 0 14 14"><path d="M4 4l6 6M10 4l-6 6"/></svg>',
  cancelled: '<svg viewBox="0 0 14 14"><path d="M4 4l6 6M10 4l-6 6"/></svg>',
} as Record<string, string>;

const clock = (startedMs: number | null, nowMs: number, className: string) =>
  startedMs === null || isStaleRunningStart(startedMs, nowMs)
    ? ""
    : `<span class="${className}" data-started-at-ms="${Math.round(startedMs)}">${formatRunningElapsed(startedMs, nowMs)}</span>`;

function tailHtml(agent: AgentView, nowMs: number): string {
  const newestCall = agent.calls.at(-1)?.key ?? "";
  const before = drawn.get(agent.key);
  drawn.set(agent.key, `${newestCall}\n${agent.said?.text ?? ""}`);
  const [callBefore, saidBefore] = before?.split("\n") ?? [];
  const isNewCall = before !== undefined && callBefore !== newestCall;
  const isNewSaid = before !== undefined && saidBefore !== agent.said?.text;
  const said = agent.said
    ? `<span class="agent-said is-${agent.said.kind}${isNewSaid ? " is-new" : ""}">${agent.said.title ? `<b>${escapeHtml(agent.said.title)}</b> ` : ""}${escapeHtml(agent.said.text)}</span>`
    : "";
  const calls = agent.calls
    .map(
      (call, index) =>
        `<span class="agent-call is-${call.tone}${isNewCall && index === agent.calls.length - 1 ? " is-new" : ""}">` +
        `<span class="agent-call-text${call.isCommand ? " is-command" : ""}">${call.name ? `<b>${escapeHtml(call.name)}</b> ` : ""}${escapeHtml(call.text)}</span>` +
        (call.startedMs !== null ? clock(call.startedMs, nowMs, "agent-took") : call.outcome ? `<span class="agent-took">${escapeHtml(call.outcome)}</span>` : "") +
        "</span>",
    )
    .join("");
  return `<span class="agent-tail" data-tail aria-hidden="true" style="${agent.isClosing ? "height" : "min-height"}:${grown.get(agent.key) ?? 0}px">${said}${calls ? `<span class="agent-calls">${calls}</span>` : ""}</span>`;
}

function rowHtml(agent: AgentView, nowMs: number): string {
  // A tail says what it does; beside one, and beside a step, the words wait for an ending.
  const words = agent.words && !((agent.step || agent.isOpen) && agent.startedMs !== null) ? agent.words : null;
  const inner =
    `<span class="agent-head"><span class="agent-mark" aria-hidden="true">${MARK[agent.state] ?? ""}</span>` +
    `<span class="agent-title">${escapeHtml(agent.title)}</span>` +
    (words ? `<span class="agent-words">${escapeHtml(words)}</span>` : `<span class="sr-only">${escapeHtml(agent.words ?? agent.state)}</span>`) +
    (agent.took ? `<span class="agent-clock">${agent.took}</span>` : clock(agent.startedMs, nowMs, "agent-clock")) +
    (agent.step ? `<span class="agent-step">${escapeHtml(agent.step)}</span>` : "") +
    "</span>" +
    (agent.isOpen ? tailHtml(agent, nowMs) : "");
  const attributes = `class="live-agent" data-testid="subagent-row"`;
  return (
    `<li class="agent" data-key="${escapeHtml(agent.key)}" data-state="${agent.state}"${agent.isOpen ? " data-open" : ""}${agent.isClosing ? " data-closing" : ""} ${agent.step ? ' data-lines="2"' : ""} style="--depth:${agent.depth}">` +
    (agent.sessionId ? `<button type="button" ${attributes} data-subagent-session="${escapeHtml(agent.sessionId)}">${inner}</button>` : `<div ${attributes}>${inner}</div>`) +
    "</li>"
  );
}

export function agentsHtml(list: AgentList, nowMs: number): string {
  // Until the settling below, no shorter than it stood.
  const height = room ? ` style="min-height:${room.height}px"` : "";
  return (
    `<ul class="live-agents" aria-label="Subagents at work"${list.isOver ? " data-over" : ""}${list.hasRested ? ' data-rested aria-hidden="true"' : ""}${height}>` +
    list.rows.map((agent) => rowHtml(agent, nowMs)).join("") +
    (list.more ? `<li class="agent agent-more"><button type="button" class="live-agent" data-show-agents><span class="agent-head">${escapeHtml(list.more)}</span></button></li>` : "") +
    "</ul>"
  );
}

const listIn = (root: ParentNode) => root.querySelector<HTMLElement>(".live-agents");

/** After an update, before the space over the live line is settled. Returns what the list keeps empty of the view. */
export function settleAgents(root: HTMLElement, spare: number): number {
  const list = listIn(root);
  if (!list || !wave) {
    room = null;
    return 0;
  }
  for (const tail of list.querySelectorAll<HTMLElement>(".agent:not([data-closing]) .agent-tail")) {
    const key = tail.closest<HTMLElement>("[data-key]")!.dataset.key!;
    grown.set(key, Math.max(grown.get(key) ?? 0, tail.offsetHeight));
    tail.style.minHeight = `${grown.get(key)}px`;
  }
  const isOver = list.hasAttribute("data-over");
  const settled = settleAgentList(list, root, room, { spare, view: window.innerHeight, isOver, hasRested: wave.hasRested });
  room = settled.room;
  for (const key of settled.closed) {
    wave.closed.add(key);
    // The next tail of an agent put back to work starts from nothing.
    grown.delete(key);
  }
  if (settled.isGone) {
    wave = null;
    room = null;
    grown.clear();
    list.remove();
    return 0;
  }
  return wave.hasRested ? room.height : 0;
}

/** "3 more working" shows them. */
export function attachAgentHandlers(scope: ParentNode, redraw: () => void): void {
  for (const button of scope.querySelectorAll("[data-show-agents]")) {
    button.addEventListener("click", () => {
      if (!wave) return;
      wave.showsAll = true;
      redraw();
    });
  }
}
