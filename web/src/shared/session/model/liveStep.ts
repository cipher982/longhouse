/**
 * The one step the agent is on right now. A turn is a loop of three things:
 * the model thinks, the model writes, or a tool runs; at the end of one the
 * agent may also wait on work it sent to the background. The web transcript and
 * the phone's both draw this as the line that always closes the transcript, so
 * whatever holds the agent up is never inside a folded row.
 */
import type { AgentEvent, SessionStateFacts } from "@/shared/api/agents";
import { parseUTC } from "@/shared/lib/dateUtils";
import {
  getInteractionDisplayInfo,
  getToolInputRecord,
  getToolIntentLabel,
  getToolSummary,
  getToolTargetText,
  isAgentLaunchInteraction,
  isHumanInteraction,
  isLivePreviewTimelineItem,
  isToolIntentAuthored,
  isToolInteractionRunning,
} from "./timelineModel";
import { normalizeAgentKey } from "./subagents";
import { stretchCalls } from "./workStretch";
import type { TimelineItem, ToolInteraction } from "./types";

type Delegation = SessionStateFacts["delegation"];

export interface LiveStep {
  kind: "tool" | "writing" | "background" | "thinking";
  /** The calls it waits on, oldest first; empty while the model thinks or writes. */
  calls: ToolInteraction[];
  /** When it started. */
  sinceMs: number | null;
  /** What it waits on, when no loaded call is that work; or what the host calls this thinking ("Compacting context"). */
  label: string | null;
}

export interface LiveStepState {
  /** The host says the main loop works. */
  working: boolean;
  /** The host says the agent stopped to wait on background work. */
  waiting: boolean;
  /** When the host last observed the activity. */
  observedAtMs: number | null;
  /** When the stream last showed the model at work, where that is known apart from the rows. */
  streamAtMs?: number | null;
  turnStartMs: number | null;
  delegation?: Delegation;
  /** The agents known to have ended, by session id and by the provider's own id (`normalizeAgentKey`). */
  agentsBack?: ReadonlySet<string>;
  /** Calls already drawn finished, by key. */
  finished?: ReadonlySet<string>;
  /** The host's name for model work that is not plain thinking. */
  thinkingLabel?: string | null;
}

/** The line's id, in the page and in the phone's document. */
export const LIVE_LINE_ID = "session-live-line";
/** Its label once every agent it waited on has ended and the parent has not gone on yet. */
export const AGENTS_BACK = "Subagents are back";
/** Lines of a running call's output an opened line shows. */
export const LIVE_OUTPUT_LINES = 12;

const at = (stamp: string | null | undefined): number | null => {
  const ms = stamp ? parseUTC(stamp).getTime() : Number.NaN;
  return Number.isFinite(ms) ? ms : null;
};

const latest = (...times: Array<number | null>): number | null => {
  const known = times.filter((ms): ms is number => ms !== null);
  return known.length > 0 ? Math.max(...known) : null;
};

/**
 * Running calls the model has not moved past: nothing was thought or said after
 * them. One in `finished` was drawn finished before, and a call never runs
 * twice: the row that says so arrived late.
 */
export function currentRunningCalls(items: readonly TimelineItem[], finished?: ReadonlySet<string>): ToolInteraction[] {
  const calls: ToolInteraction[] = [];
  for (let index = items.length - 1; index >= 0; index -= 1) {
    const item = items[index];
    if (item.kind === "reasoning" || item.kind === "message") break;
    if (item.kind === "tool" && isToolInteractionRunning(item.interaction) && !finished?.has(item.interaction.key)) calls.unshift(item.interaction);
  }
  return calls;
}

const ENDED_TASK = new Set(["completed", "failed", "stopped", "killed", "cancelled", "canceled", "error"]);

/** Which background tasks have reported their end in the loaded transcript. */
function endedTasks(items: readonly TimelineItem[]): Set<string> {
  const ended = new Set<string>();
  for (const item of items) {
    if (item.kind !== "provider_notification") continue;
    for (const event of item.stream ?? [item.event]) {
      const notice = event.task_notification;
      if (!notice) continue;
      for (const entry of [notice, ...(notice.additional_items ?? [])]) {
        if (entry.task_id && ENDED_TASK.has((entry.status ?? "").toLowerCase())) ended.add(entry.task_id);
      }
    }
  }
  return ended;
}

/**
 * Calls that returned because their command moved to the background and still
 * runs there, by interaction key. The provider's registry says which tasks run,
 * but Claude reports it only when a turn stops, so a call newer than the
 * registry runs until its own notice says it ended.
 */
export function backgroundRunningCalls(items: readonly TimelineItem[], delegation: Delegation): Set<string> {
  const running = new Set<string>();
  const calls = stretchCalls(items).filter((call) => call.callEvent?.background_task_id);
  if (calls.length === 0) return running;
  const ended = endedTasks(items);
  const listed = new Map((delegation?.items ?? []).map((task) => [task.id, (task.status ?? "").toLowerCase()]));
  const registryMs = delegation?.state === "unknown" ? null : at(delegation?.observed_at);
  for (const call of calls) {
    const task = call.callEvent!.background_task_id!;
    if (ended.has(task)) continue;
    const status = listed.get(task);
    const movedMs = at(call.resultEvent?.timestamp ?? call.timestamp);
    if (status !== undefined ? !ENDED_TASK.has(status) : registryMs === null || (movedMs !== null && movedMs > registryMs)) {
      running.add(call.key);
    }
  }
  return running;
}

function endOf(item: TimelineItem): number | null {
  if (item.kind === "tool" || item.kind === "activity_group") {
    return latest(...stretchCalls([item]).map((call) => at(call.resultEvent?.timestamp ?? call.timestamp)));
  }
  return "event" in item ? at(item.event.timestamp) : null;
}

const turnEndOf = (item: TimelineItem | undefined): AgentEvent["turn_end"] => {
  if (!item) return null;
  if ("event" in item) return item.event.turn_end;
  const last = stretchCalls([item]).at(-1);
  return last?.resultEvent?.turn_end ?? last?.callEvent?.turn_end;
};

/** The step the agent is on, or null when it is on none: at rest, ended, or waiting for the user. */
export function liveStep(items: readonly TimelineItem[], state: LiveStepState): LiveStep | null {
  const last = items.at(-1);
  const current = currentRunningCalls(items, state.finished);
  // The page often has a call, a thought or a reply before the state read says so.
  const isAhead =
    (last !== undefined && isLivePreviewTimelineItem(last) && (endOf(last) ?? 0) > (state.observedAtMs ?? 0)) ||
    (state.streamAtMs ?? 0) > (state.observedAtMs ?? 0) ||
    (state.observedAtMs !== null && current.some((call) => (at(call.timestamp) ?? 0) > state.observedAtMs!));
  const working = state.working || isAhead;

  const running = working || state.waiting ? current : [];
  // A question is the user's step, and its card asks it.
  if (running.some(isHumanInteraction)) return null;
  if (running.length > 0) {
    return { kind: "tool", calls: running, sinceMs: at(running[0].callEvent?.timestamp ?? running[0].timestamp), label: null };
  }
  if (state.waiting) {
    const inBackground = backgroundRunningCalls(items, state.delegation);
    const calls = stretchCalls(items).filter((call) => inBackground.has(call.key));
    if (calls.length > 0) return { kind: "background", calls, sinceMs: at(calls[0].timestamp), label: null };
    const open = (state.delegation?.items ?? []).filter((item) => !ENDED_TASK.has((item.status ?? "").toLowerCase()));
    // The agents and the parent's own report of them are read apart, so one
    // that is back may still be in the report.
    const task = open.find((item) => !state.agentsBack?.has(item.session_id ?? "") && !state.agentsBack?.has(normalizeAgentKey(item.id) ?? ""));
    if (!task && open.length > 0) return { kind: "background", calls: [], sinceMs: null, label: AGENTS_BACK };
    return {
      kind: "background",
      calls: [],
      sinceMs: at(task?.started_at ?? task?.first_observed_at),
      label: task?.description?.trim() || "Waiting on background work",
    };
  }
  if (!working) return null;
  if (last?.kind === "message" && last.event.role === "assistant" && isLivePreviewTimelineItem(last)) {
    return { kind: "writing", calls: [], sinceMs: at(last.event.timestamp), label: null };
  }
  // The transcript saw the turn end before the state did: nothing follows it
  // unless a newer turn has started.
  const endedMs = at(turnEndOf(last)?.ended_at);
  if (endedMs !== null && (state.turnStartMs ?? 0) <= endedMs) return null;
  // One stretch of thinking may write several thoughts: it began when what came before them ended.
  let index = items.length - 1;
  while (index >= 0 && items[index].kind === "reasoning") index -= 1;
  return { kind: "thinking", calls: [], sinceMs: latest(index >= 0 ? endOf(items[index]) : null, state.turnStartMs), label: state.thinkingLabel ?? null };
}

/**
 * The step as a line above a list of the agents at work. The list names them,
 * so a call that only started one is not repeated, and with nothing else going
 * the line says what the list is.
 */
export function liveStepBesideAgents(step: LiveStep | null, agentCount: number): LiveStep | null {
  if (agentCount === 0 || step?.kind === "thinking" || step?.kind === "writing") return step;
  const calls = step?.calls ?? [];
  const others = calls.filter((call) => !isAgentLaunchInteraction(call));
  // A launch the roster has not caught up with is still the line's to show.
  if (calls.length - others.length > agentCount) return step;
  if (step && others.length > 0) return { ...step, calls: others, sinceMs: at(others[0].callEvent?.timestamp ?? others[0].timestamp) };
  const agents = `${agentCount} subagent${agentCount === 1 ? "" : "s"}`;
  // Each agent has its own clock.
  return { kind: "background", calls: [], sinceMs: null, label: step ? `Waiting on ${agents}` : `${agents} running` };
}

export interface CallText {
  /** The literal command, on one line. Only this is ever drawn after a `$`. */
  command: string | null;
  /** The tool, where the text does not already say what the step does. */
  name: string | null;
  /** The agent's own description, or the served one-line text of a call that is no command. */
  text: string | null;
}

/** A call in one line: a command and what it is for, or what another tool does. */
export function callText(call: ToolInteraction): CallText {
  const info = getInteractionDisplayInfo(call);
  const intent = getToolIntentLabel(call);
  const authored = intent !== null && isToolIntentAuthored(call);
  const target = getToolTargetText(call);
  // A Codex script that names no command it ran is code, and stdin is not a command either.
  if (info.icon === "$" && info.displayName !== "Script" && call.toolName !== "write_stdin" && target) {
    return { command: target.replace(/\s*\n\s*/g, " ↵ "), name: null, text: authored ? intent : null };
  }
  return { command: null, name: authored || info.icon === "$" ? null : info.displayName, text: intent ?? getToolSummary(call) };
}

/**
 * A declared timeout in seconds, only where the unit is known: `timeout_ms`
 * anywhere; Claude Code's Bash `timeout` (milliseconds in its tool schema);
 * OMP's bash `timeout` (seconds — a 240 budget around three 60 s sleeps in
 * server/tests_lite/fixtures/omp_background_result). Anything else draws no
 * track rather than a guessed one.
 */
export function declaredTimeoutSeconds(interaction: ToolInteraction, provider: string | null): number | null {
  const input = getToolInputRecord(interaction.callEvent?.tool_input_json);
  if (!input) return null;
  const positive = (value: unknown) => (typeof value === "number" && Number.isFinite(value) && value > 0 ? value : null);
  const ms = positive(input.timeout_ms);
  if (ms != null) return ms / 1_000;
  const timeout = positive(input.timeout);
  if (timeout == null) return null;
  if (provider === "claude") return timeout / 1_000;
  if (provider === "omp") return timeout;
  return null;
}

/** The last non-blank lines of a running call's output so far, when the live preview supplied it. */
export function liveOutput(interaction: ToolInteraction, count: number): string | null {
  const text = interaction.callEvent?.tool_output_text || interaction.resultEvent?.tool_output_text;
  if (typeof text !== "string" || !text.trim()) return null;
  const lines = text
    .replace(/\r\n?/g, "\n")
    .split("\n")
    .map((line) => line.trimEnd())
    .filter((line) => line.trim().length > 0);
  return lines.length ? lines.slice(-count).join("\n") : null;
}
