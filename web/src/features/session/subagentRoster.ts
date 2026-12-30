import type { SessionStateFacts, SessionSubagent, SubagentReference } from "@/shared/api/agents";
import { activityEvidenceIsLive } from "@/shared/session/activityEvidence";
import { instantMs } from "@/shared/lib/dateUtils";
import { flattenSubagentTree, normalizeAgentKey, subagentLiveTone } from "@/shared/session/model/subagents";

type Delegation = SessionStateFacts["delegation"];
type Task = NonNullable<NonNullable<Delegation>["items"]>[number];

function normalizeStatus(raw: string | null | undefined) {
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

type Status = ReturnType<typeof normalizeStatus>;

function terminal(status: Status) {
  return status === "failed" || status === "cancelled" || status === "done";
}

function isWorkerTask(task: Task) {
  return !task.internal && ["subagent", "agent", "teammate"].includes(task.kind);
}

export function taskStatus(task: Task) {
  const outcome = normalizeStatus(task.status);
  if (terminal(outcome) || outcome === "queued") return outcome;
  const progress = normalizeStatus(task.native_progress?.status);
  return progress === "unknown" ? outcome : progress;
}

// Workers can publish before their transcript arrives, and their commits
// need not advance the parent's stream. Only follow live assignments.
export function followWorkers(delegation: Delegation, now: number) {
  return delegation?.state === "pending" && activityEvidenceIsLive(delegation, now)
    && !!delegation.items?.some(isWorkerTask);
}

export type Worker = {
  key: string;
  sessionId?: string | null;
  /** The provider's own id for it, normalized. */
  nativeId?: string | null;
  title: string;
  depth: number;
  status: Status;
  /** What it is doing now, while it is active. */
  step?: string | null;
  startedAt?: string | null;
  /** When it last wrote anything. */
  lastActivityAt?: string | null;
  /** How long a finished one took. */
  durationMs?: number | null;
  /** Tool calls it has made. */
  calls?: number | null;
  /** What its own work it stopped to wait for, counted by kind. */
  waitingOn?: Record<string, number> | null;
  /** The last thing it wrote. */
  lastWords?: string | null;
};

export function isActiveWorker(worker: Worker) {
  return activeStatus(worker.status);
}

function activeStatus(status: Status) {
  return ["queued", "running", "waiting", "starting", "blocked"].includes(status);
}

/** Those that ended, by every id a report may name them by (`LiveStepState.agentsBack`). */
export function idsOfThoseBack(workers: readonly Worker[]): Set<string> {
  return new Set(workers.filter((worker) => terminal(worker.status)).flatMap((worker) => [worker.sessionId, worker.nativeId].filter((id): id is string => Boolean(id))));
}

/** An agent this turn started that is back. */
export function isBackThisTurn(worker: Worker, turnStartMs: number | null): boolean {
  return turnStartMs !== null && terminal(worker.status) && instantMs(worker.startedAt) >= turnStartMs;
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
 * agent works; one that is back gives its place to the next agent still
 * working, so nothing moves and the list is mostly live.
 */
export function pickRows(shown: readonly string[], workers: readonly Worker[], most: number): string[] {
  const byKey = new Map(workers.map((worker) => [worker.key, worker] as const));
  const rows = shown.filter((key) => byKey.has(key)).slice(0, most);
  const waiting = workers.filter((worker) => !rows.includes(worker.key));
  const working = waiting.filter(isActiveWorker);
  for (let at = 0; at < rows.length && working.length > 0; at += 1) {
    if (!isActiveWorker(byKey.get(rows[at])!)) rows[at] = working.shift()!.key;
  }
  const rest = [...working, ...waiting.filter((worker) => !isActiveWorker(worker))].filter((worker) => !rows.includes(worker.key));
  return [...rows, ...rest.slice(0, most - rows.length).map((worker) => worker.key)];
}

/** "waiting on a command": what an agent that stopped is waiting for, from its own transcript. */
export function waitWords(waitingOn: Worker["waitingOn"]): string | null {
  const kinds = Object.entries(waitingOn ?? {}).filter(([, count]) => count > 0);
  if (kinds.length === 0) return null;
  const noun = { shell: "command", timer: "timer", subagent: "subagent" }[kinds.length === 1 ? kinds[0][0] : ""] ?? "task";
  const count = kinds.reduce((sum, [, n]) => sum + n, 0);
  return count === 1 ? `waiting on a ${noun}` : `waiting on ${count} ${noun}s`;
}

const CLOCK_SKEW_MS = 5000;
function latest(...dates: (string | null | undefined)[]) {
  return Math.max(...dates.map(date => Date.parse(date ?? "")).filter(Number.isFinite));
}

function taskTime(task: Task) {
  return latest(task.started_at, task.native_progress?.observed_at, task.last_activity_at, terminal(taskStatus(task)) ? task.ended_at : null);
}

function workerStatus(child: SessionSubagent, task?: Task): Status {
  const observed = subagentLiveTone(child);
  if (!task) return observed;
  const reported = taskStatus(task);
  if (reported === "unknown") return observed;
  // A fresh assignment can resume a completed agent. A recent result cannot
  // conclude a later run. With no reliable order, prefer terminal evidence.
  if (terminal(observed) !== terminal(reported)) {
    const finishedAt = Date.parse(child.metadata?.finished_at ?? "");
    const childTime = terminal(observed) && Number.isFinite(finishedAt)
      ? finishedAt : latest(child.last_activity_at, child.ended_at, child.metadata?.live_observed_at);
    const delegatedTime = taskTime(task);
    if (Number.isFinite(childTime) && Number.isFinite(delegatedTime)) {
      if (terminal(observed) && delegatedTime > childTime + CLOCK_SKEW_MS) return reported;
      if (terminal(reported) && childTime > delegatedTime + CLOCK_SKEW_MS) return observed;
    }
  }
  if (observed === "failed" || observed === "cancelled") return observed;
  if (terminal(reported)) return reported;
  return terminal(observed) ? observed : reported;
}

/** Share the roster's resolved states with the tool rows and their counts. */
export function withWorkerStatuses(children: SessionSubagent[], workers: Worker[]): SessionSubagent[] {
  const bySession = new Map(workers.map(worker => [worker.sessionId, worker.status] as const));
  return children.map(child => {
    const status = bySession.get(child.session_id);
    if (!status || subagentLiveTone(child) === status) return child;
    return { ...child, finished: terminal(status), live_status: status === "done" ? null : status };
  });
}

function referenceTitle(ref: SubagentReference) {
  for (const key of ["description", "role", "name", "agent_nickname", "agent_role", "subagent_type", "agent_path"]) {
    const value = ref.metadata?.[key];
    if (typeof value === "string" && value.trim()) return value;
  }
  return ref.provider_session_id;
}

/** Exact transcript links take precedence. A shared workflow run is never a worker ID. */
export function subagentRoster(
  children: readonly SessionSubagent[],
  references: readonly SubagentReference[],
  delegation: Delegation,
  now: number,
  parentSessionId?: string | null,
): Worker[] {
  const rows: Worker[] = [];
  const lookup = new Map(children.map(c => [c.session_id, c]));
  const nativeOwners = new Map<string, string | null>();
  for (const child of children) {
    const direct = child.parent_session_id ? child.parent_session_id === parentSessionId
      : !child.parent_agent_id && (child.spawn_depth ?? 1) <= 1;
    if (!direct || child.metadata?.origin_kind === "hatch_automation") continue;
    const id = normalizeAgentKey(child.provider_session_id);
    if (id) nativeOwners.set(id, nativeOwners.has(id) ? null : child.session_id);
  }
  const unresolved = new Map<string, SubagentReference>();
  for (const ref of references) {
    if (ref.kind !== "delegation.spawn" || ref.session_id) continue;
    const native = normalizeAgentKey(ref.provider_session_id);
    if (native && !nativeOwners.has(native) && !unresolved.has(native)) unresolved.set(native, ref);
  }

  // A terminal observation survives expiry. A bare job ID from a past
  // registry cannot establish another child on its own.
  const recent = delegation?.recent_items?.filter(task => terminal(normalizeStatus(task.status))) ?? [];
  const active = delegation?.state === "pending" && activityEvidenceIsLive(delegation, now)
    ? delegation.items ?? [] : [];
  const tasks = new Map<string, Task>();
  for (const task of [...recent, ...active]) {
    if (!isWorkerTask(task)) continue;
    const native = normalizeAgentKey(task.id);
    if (!native) continue;
    const owner = task.session_id || nativeOwners.get(native);
    const key = owner || "task:" + native;
    const finished = terminal(taskStatus(task));
    if (finished && !owner && !unresolved.has(native)) continue;
    const previous = tasks.get(key);
    if (previous) {
      const before = taskTime(previous);
      const after = taskTime(task);
      if (Number.isFinite(before) && (after < before ||
        (terminal(taskStatus(previous)) && !finished && after <= before + CLOCK_SKEW_MS))) continue;
    }
    tasks.set(key, task);
  }
  // One key from the assignment to the last row of its transcript.
  const keyOf = (child: SessionSubagent) => {
    const native = normalizeAgentKey(child.provider_session_id);
    return native && nativeOwners.get(native) === child.session_id ? "task:" + native : child.session_id;
  };
  for (const { child, depth } of flattenSubagentTree(children)) {
    const session = lookup.get(child.session_id)!;
    const task = tasks.get(child.session_id);
    tasks.delete(child.session_id);
    if (task) unresolved.delete(normalizeAgentKey(task.id)!);
    const progress = task?.native_progress;
    const status = workerStatus(session, task);
    const step = activeStatus(status) && status !== "queued"
      ? progress?.step_label || progress?.last_intent || progress?.current_tool ||
        session.metadata?.live_step_label || session.metadata?.live_current_tool
      : null;
    rows.push({
      key: keyOf(session),
      sessionId: child.session_id,
      nativeId: normalizeAgentKey(child.provider_session_id),
      title: child.description || task?.description || child.title || child.first_user_message_preview || child.agent_type || child.session_id.slice(0, 8),
      status,
      step,
      depth,
      startedAt: task?.started_at || child.started_at || task?.first_observed_at,
      lastActivityAt: session.last_activity_at,
      durationMs: progress?.duration_ms ?? child.duration_ms,
      calls: child.tool_calls || progress?.tool_count,
      waitingOn: status === "running" || status === "waiting" ? session.metadata?.waiting_on : null,
      lastWords: child.last_visible_text_preview,
    });
  }
  // An assignment may arrive before the child's first committed transcript.
  const early: Worker[] = [];
  for (const task of tasks.values()) {
    const native = normalizeAgentKey(task.id)!;
    const ref = unresolved.get(native);
    unresolved.delete(native);
    const status = taskStatus(task);
    early.push({
      key: "task:" + native,
      sessionId: task.session_id,
      nativeId: native,
      title: task.description || (ref && referenceTitle(ref)) || task.agent_type || task.id,
      status,
      step: activeStatus(status) && status !== "queued" ? task.native_progress?.last_intent || task.native_progress?.step_label || task.native_progress?.current_tool : null,
      depth: Math.max(0, (task.spawn_depth ?? 1) - 1),
      startedAt: task.started_at || task.first_observed_at,
      durationMs: task.native_progress?.duration_ms,
      calls: task.native_progress?.tool_count,
    });
  }
  rows.unshift(...early);
  // Historical spawn evidence alone proves neither completion nor activity.
  for (const [native, ref] of unresolved) {
    rows.push({
      key: "ref:" + native,
      title: referenceTitle(ref),
      status: "unknown",
      depth: 0,
    });
  }
  return rows;
}

/**
 * The background work the transcript's live line does not list: commands,
 * monitors, tasks, and an agent whose state nobody knows. What a listed agent
 * runs itself stays too: its line does not say so. A report past its window
 * comes back whole, because the live line then lists no one.
 */
export function workBesideAgents(delegation: Delegation, now: number): Delegation {
  if (delegation?.state !== "pending" || !activityEvidenceIsLive(delegation, now)) return delegation;
  const items = delegation.items ?? [];
  if (!items.some(task => isWorkerTask(task) && activeStatus(taskStatus(task)))) return delegation;
  const rest = items.filter(task => {
    if (!isWorkerTask(task)) return !task.internal;
    const status = taskStatus(task);
    return !activeStatus(status) && !terminal(status);
  });
  const count = Math.max(rest.length, (delegation.count ?? 0) - (items.length - rest.length));
  if (count === 0) return undefined;
  const kinds: Record<string, number> = {};
  for (const task of rest) kinds[task.kind] = (kinds[task.kind] ?? 0) + 1;
  return {
    ...delegation,
    count,
    items: rest,
    recent_items: delegation.recent_items?.filter(task => !isWorkerTask(task)),
    kinds,
    // The server's line counted the agents.
    summary: null,
  };
}
