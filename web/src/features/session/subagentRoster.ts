import type { SessionStateFacts, SessionSubagent, SubagentReference } from "@/shared/api/agents";
import { delegationEvidenceIsLive } from "@/shared/session/activityEvidence";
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
  return delegation?.state === "pending" && delegationEvidenceIsLive(delegation, now)
    && !!delegation.items?.some(isWorkerTask);
}

export type Worker = {
  key: string;
  sessionId?: string | null;
  title: string;
  depth: number;
  parentTitle?: string;
  status: Status;
  detail?: string | null;
  lastActivity?: string | null;
  model?: string | null;
  calls?: number | null;
  duration?: number | null;
  hatch?: boolean;
};

export function isActiveWorker(worker: Worker) {
  return activeStatus(worker.status);
}

function activeStatus(status: Status) {
  return ["queued", "running", "waiting", "starting", "blocked"].includes(status);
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

/** Share the panel's resolved states with inline transcript rows and counts. */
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
  const active = delegation?.state === "pending" && delegationEvidenceIsLive(delegation, now)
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
  const ancestors: Worker[] = [];
  for (const { child, depth } of flattenSubagentTree(children)) {
    const session = lookup.get(child.session_id)!;
    const task = tasks.get(child.session_id);
    tasks.delete(child.session_id);
    if (task) unresolved.delete(normalizeAgentKey(task.id)!);
    const progress = task?.native_progress;
    const status = workerStatus(session, task);
    const liveDetail = activeStatus(status) && status !== "queued"
      ? progress?.step_label || progress?.last_intent || progress?.current_tool ||
        session.metadata?.live_step_label || session.metadata?.live_current_tool
      : null;
    const parent = ancestors[depth - 1];
    const worker: Worker = {
      key: child.session_id,
      sessionId: child.session_id,
      title: child.description || task?.description || child.title || child.first_user_message_preview || child.agent_type || child.session_id.slice(0, 8),
      status,
      detail: liveDetail || child.last_visible_text_preview,
      depth,
      // A nested worker can outlive its parent. Name that parent when
      // the panel puts the two in different sections.
      parentTitle: parent && isActiveWorker(parent) !== activeStatus(status) ? parent.title : undefined,
      lastActivity: progress?.observed_at || session.last_activity_at,
      model: child.model || task?.model || child.provider,
      calls: progress?.tool_count ?? child.tool_calls,
      duration: progress?.duration_ms ?? child.duration_ms,
      hatch: session.metadata?.origin_kind === "hatch_automation",
    };
    ancestors[depth] = worker;
    rows.push(worker);
  }
  // An assignment may arrive before the child's first committed transcript.
  for (const [key, task] of tasks) {
    const native = normalizeAgentKey(task.id)!;
    const ref = unresolved.get(native);
    unresolved.delete(native);
    const status = taskStatus(task);
    rows.unshift({
      key,
      sessionId: task.session_id,
      title: task.description || (ref && referenceTitle(ref)) || task.agent_type || task.id,
      status,
      detail: activeStatus(status) && status !== "queued" ? task.native_progress?.last_intent || task.native_progress?.step_label || task.native_progress?.current_tool : null,
      depth: Math.max(0, (task.spawn_depth ?? 1) - 1),
      lastActivity: task.ended_at || task.native_progress?.observed_at || task.last_activity_at,
      model: task.model,
      calls: task.native_progress?.tool_count ?? task.tool_calls,
      duration: task.native_progress?.duration_ms,
    });
  }
  // Historical spawn evidence alone proves neither completion nor activity.
  for (const [native, ref] of unresolved) {
    rows.push({
      key: "ref:" + native,
      title: referenceTitle(ref),
      status: "unknown",
      depth: 0,
      lastActivity: ref.at,
    });
  }
  return rows;
}
