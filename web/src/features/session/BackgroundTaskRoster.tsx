import { taskStatus } from "./subagentRoster";
import { Fragment, useId, useMemo, useRef, useState, type ReactNode } from "react";
import { Link, useInRouterContext } from "react-router";
import type { SessionStateFacts } from "@/shared/api/agents";
import { useDismiss } from "@/shared/hooks/useDismiss";
import { delegationEvidenceIsLive } from "@/shared/session/activityEvidence";
import { formatTurnDuration } from "@/shared/session/model";
import { instantMs, parseUTC, serverTimeMs } from "@/shared/lib/dateUtils";
import "./chat/session-status-strip.css";

type DelegationTask = NonNullable<NonNullable<SessionStateFacts["delegation"]>["items"]>[number];

type TaskCategory = "agent" | "command" | "monitor" | "task";

interface RosterTreeNode {
  task: DelegationTask;
  depth: number;
  ownedCommands: number;
}

const MAX_LIVE_TASK_ELAPSED_MS = 86_400_000;

function classifyTaskCategory(kind: string | null | undefined): TaskCategory {
  const normalized = (kind ?? "").trim().toLowerCase();
  if (normalized.includes("monitor")) return "monitor";
  if (normalized === "shell" || normalized === "bash" || normalized === "command") return "command";
  if (
    normalized === "subagent" ||
    normalized === "agent" ||
    normalized === "teammate" ||
    normalized === "workflow"
  ) {
    return "agent";
  }
  return "task";
}

function normalizeTaskAgentKey(id: string | null | undefined): string | null {
  if (!id) return null;
  const trimmed = id.trim();
  if (!trimmed) return null;
  return trimmed.startsWith("agent-") ? trimmed.slice(6) : trimmed;
}

function taskSortPriority(task: DelegationTask): number {
  const status = (task.native_progress?.status ?? task.status ?? "").trim().toLowerCase();
  if (status === "failed" || status === "error") return 0;
  if (status === "waiting" || status === "idle" || status === "paused") return 2;
  return 1;
}

function buildRosterTree(items: readonly DelegationTask[]): RosterTreeNode[] {
  if (items.length === 0) return [];
  const agents = items
    .filter((item) => classifyTaskCategory(item.kind) === "agent")
    .sort((a, b) => taskSortPriority(a) - taskSortPriority(b));
  const nonAgents = items.filter((item) => classifyTaskCategory(item.kind) !== "agent");

  const byAgentKey = new Map<string, DelegationTask>();
  for (const item of agents) {
    const key = normalizeTaskAgentKey(item.id);
    if (key && !byAgentKey.has(key)) byAgentKey.set(key, item);
  }

  const childrenMap = new Map<string, DelegationTask[]>();
  const ownedCommandCounts = new Map<string, number>();
  const roots: DelegationTask[] = [];
  const topLevelNonAgents: DelegationTask[] = [];

  for (const item of agents) {
    const parentKey = normalizeTaskAgentKey(item.parent_agent_id);
    const parent = parentKey ? byAgentKey.get(parentKey) : undefined;
    if (parent && parent.id !== item.id) {
      const list = childrenMap.get(parent.id) ?? [];
      list.push(item);
      childrenMap.set(parent.id, list);
    } else {
      roots.push(item);
    }
  }

  // Nest child commands/monitors under their owning agent when parent_agent_id is present.
  for (const item of nonAgents) {
    const parentKey = normalizeTaskAgentKey(item.parent_agent_id);
    const parent = parentKey ? byAgentKey.get(parentKey) : undefined;
    if (parent && parent.id !== item.id) {
      const list = childrenMap.get(parent.id) ?? [];
      list.push(item);
      childrenMap.set(parent.id, list);
      if (classifyTaskCategory(item.kind) === "command") {
        ownedCommandCounts.set(parent.id, (ownedCommandCounts.get(parent.id) ?? 0) + 1);
      }
    } else {
      topLevelNonAgents.push(item);
    }
  }

  const visited = new Set<string>();
  const flattened: RosterTreeNode[] = [];
  const walk = (task: DelegationTask, depth: number) => {
    if (visited.has(task.id)) return;
    visited.add(task.id);
    flattened.push({ task, depth, ownedCommands: ownedCommandCounts.get(task.id) ?? 0 });
    for (const child of childrenMap.get(task.id) ?? []) {
      walk(child, depth + 1);
    }
  };
  for (const root of roots) {
    walk(root, 0);
  }
  const topCommands = topLevelNonAgents.filter((item) => classifyTaskCategory(item.kind) === "command");
  const topMonitors = topLevelNonAgents.filter((item) => classifyTaskCategory(item.kind) === "monitor");
  const topTasks = topLevelNonAgents.filter((item) => classifyTaskCategory(item.kind) === "task");
  for (const item of topCommands) flattened.push({ task: item, depth: 0, ownedCommands: 0 });
  for (const item of topMonitors) flattened.push({ task: item, depth: 0, ownedCommands: 0 });
  for (const item of topTasks) flattened.push({ task: item, depth: 0, ownedCommands: 0 });
  return flattened;
}

type TaskTone = "queued" | "running" | "waiting" | "failed" | "cancelled" | "done" | "unknown";

function taskStatusTone(task: DelegationTask): TaskTone {
  const status = taskStatus(task);
  if (status === "blocked") return "waiting";
  if (status === "idle" || status === "starting") return "unknown";
  return status;
}

function formatTaskElapsedMs(
  task: DelegationTask,
  nowMs: number,
  delegation: SessionStateFacts["delegation"] | null | undefined,
): number | null {
  const validUntilMs = instantMs(delegation?.valid_until);
  const serverNow = serverTimeMs(nowMs);
  const observedMs = delegation?.observed_at ? parseUTC(delegation.observed_at).getTime() : Number.NaN;
  const boundedNowMs = Number.isFinite(validUntilMs)
    ? Math.min(serverNow, validUntilMs)
    : Number.isFinite(observedMs) && serverNow - observedMs > 120_000
      ? observedMs
      : serverNow;
  if (!task.ended_at) {
    const anchor = task.started_at ?? task.first_observed_at ?? task.registered_at;
    if (anchor) {
      const startMs = parseUTC(anchor).getTime();
      if (Number.isFinite(startMs)) {
        const diff = boundedNowMs - startMs;
        if (diff >= 0 && diff <= MAX_LIVE_TASK_ELAPSED_MS) {
          return Math.max(task.native_progress?.duration_ms ?? 0, diff);
        }
      }
    }
  }
  if (typeof task.native_progress?.duration_ms === "number" && Number.isFinite(task.native_progress.duration_ms)) {
    return Math.max(0, task.native_progress.duration_ms);
  }
  return null;
}


const isVisible = (item: DelegationTask) => !(item as { internal?: boolean | null }).internal;

function plural(count: number, word: string): string {
  return `${count} ${word}${count === 1 ? "" : "s"}`;
}

/**
 * "3 agents, 1 command running". Commands and monitors an agent owns roll up
 * under that agent instead of being counted twice.
 */
export function summarizeRunningWork(
  items: readonly DelegationTask[],
  pendingBackgroundAgentCount: number | null | undefined,
): string {
  const visible = items.filter(isVisible);
  if (visible.length === 0) {
    const pending = pendingBackgroundAgentCount ?? 0;
    return pending > 0 ? `${plural(pending, "agent")} running` : "";
  }
  const agents = visible.filter((item) => classifyTaskCategory(item.kind) === "agent");
  const agentKeys = new Set(agents.map((item) => normalizeTaskAgentKey(item.id)).filter(Boolean));
  const unowned = (category: TaskCategory) =>
    visible.filter(
      (item) =>
        classifyTaskCategory(item.kind) === category &&
        !agentKeys.has(normalizeTaskAgentKey(item.parent_agent_id)),
    ).length;
  const parts: string[] = [];
  const waiting = agents.filter((item) => taskStatusTone(item) === "waiting").length;
  if (agents.length > 0) parts.push(plural(agents.length, "agent") + (waiting ? ` (${waiting} waiting)` : ""));
  const commands = unowned("command");
  const monitors = unowned("monitor");
  const tasks = unowned("task");
  if (commands > 0) parts.push(plural(commands, "command"));
  if (monitors > 0) parts.push(plural(monitors, "monitor"));
  if (tasks > 0) parts.push(plural(tasks, "task"));
  return visible.every((item) => taskStatusTone(item) === "running")
    ? `${parts.join(", ")} running` : parts.join(", ");
}

/** A count-only registry, in the same words: "2 agents, 1 command running". */
function summarizeAggregate(delegation: NonNullable<SessionStateFacts["delegation"]>): string {
  const kinds = delegation.kinds ?? {};
  let agents = 0;
  let commands = 0;
  let monitors = 0;
  for (const [kind, value] of Object.entries(kinds)) {
    const category = classifyTaskCategory(kind);
    if (category === "agent") agents += value ?? 0;
    else if (category === "command") commands += value ?? 0;
    else if (category === "monitor") monitors += value ?? 0;
  }
  const parts: string[] = [];
  if (agents > 0) parts.push(plural(agents, "agent"));
  if (commands > 0) parts.push(plural(commands, "command"));
  if (monitors > 0) parts.push(plural(monitors, "monitor"));
  if (parts.length === 0) parts.push(plural(delegation.count ?? 0, "background task"));
  return `${parts.join(", ")} running`;
}

/** Finished work that belongs to the batch still running: it ended after the oldest live item started. */
function finishedInBatch(
  delegation: SessionStateFacts["delegation"] | null | undefined,
  active: readonly DelegationTask[],
): DelegationTask[] {
  const recent = (delegation?.recent_items ?? []).filter(isVisible);
  if (recent.length === 0 || active.length === 0) return [];
  const starts = active
    .map((item) => item.started_at ?? item.first_observed_at ?? item.registered_at)
    .filter((value): value is string => Boolean(value))
    .map((value) => parseUTC(value).getTime())
    .filter(Number.isFinite);
  if (starts.length === 0) return [];
  const since = Math.min(...starts);
  return recent.filter((item) => {
    if (!item.ended_at) return false;
    const ended = parseUTC(item.ended_at).getTime();
    return Number.isFinite(ended) && ended >= since;
  });
}

function formatClock(value: string | null | undefined): string | null {
  if (!value) return null;
  const ms = parseUTC(value).getTime();
  if (!Number.isFinite(ms)) return null;
  return new Date(ms).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
}

function TaskIcon({ tone }: { tone: TaskTone }) {
  return <span className={`status-strip-icon status-strip-icon--${tone}`} aria-hidden="true" />;
}

const TONE_WORD: Record<TaskTone, string> = {
  running: "running",
  queued: "queued",
  waiting: "waiting on its own work",
  failed: "failed",
  done: "finished",
  cancelled: "cancelled",
  unknown: "no recent update",
};

function BackgroundWorkRows({
  delegation,
  active,
  finished,
  nowMs,
  live,
  onNavigate,
}: {
  delegation: SessionStateFacts["delegation"] | null | undefined;
  active: readonly DelegationTask[];
  finished: readonly DelegationTask[];
  nowMs: number;
  /** False once the report is past its window: live rows then claim nothing. */
  live: boolean;
  onNavigate: () => void;
}) {
  const inRouter = useInRouterContext();
  const rows = useMemo(() => {
    // Failures first, then live work as a tree, then what finished in this batch.
    const all = [...active, ...finished];
    const tree = buildRosterTree(all);
    const rank = (tone: TaskTone) => (tone === "failed" ? 0 : tone === "done" || tone === "cancelled" ? 2 : 1);
    const roots: RosterTreeNode[][] = [];
    for (const node of tree) {
      if (node.depth === 0 || roots.length === 0) roots.push([node]);
      else roots[roots.length - 1].push(node);
    }
    return roots
      .map((group, index) => ({ group, index, rank: Math.min(...group.map((node) => rank(taskStatusTone(node.task)))) }))
      .sort((a, b) => a.rank - b.rank || a.index - b.index)
      .flatMap(({ group }) => group);
  }, [active, finished]);

  return (
    <ul className="status-strip-panel__rows" data-testid="session-background-work-list">
      {rows.map(({ task, depth }) => {
        const reported = taskStatusTone(task);
        const tone: TaskTone = !live && (reported === "queued" || reported === "running" || reported === "waiting") ? "unknown" : reported;
        const title = task.description?.trim() || task.id;
        const step =
          tone === "failed"
            ? task.native_progress?.step_label?.trim() || "failed"
            : tone === "done" || tone === "cancelled" || tone === "queued"
              ? TONE_WORD[tone]
              : tone === "unknown"
                ? "no recent update"
                : task.native_progress?.step_label?.trim() || (tone === "waiting" ? "Waiting on its own work" : "");
        const elapsedMs = tone === "done" || tone === "cancelled" || tone === "failed" ? null : formatTaskElapsedMs(task, nowMs, delegation);
        const when = elapsedMs != null ? formatTurnDuration(elapsedMs) : formatClock(task.ended_at);
        const href = task.session_id ? `/timeline/${task.session_id}` : null;
        const name = href ? (
          inRouter ? (
            <Link className="status-strip-panel__name is-link" to={href} onClick={onNavigate}>
              {title}
            </Link>
          ) : (
            <a className="status-strip-panel__name is-link" href={href} onClick={onNavigate}>
              {title}
            </a>
          )
        ) : (
          <span className="status-strip-panel__name" title={title}>
            {title}
          </span>
        );
        return (
          <li
            key={task.id}
            className={`status-strip-panel__row status-strip-panel__row--${tone}`}
            data-testid="session-background-work-item"
            data-task-kind={classifyTaskCategory(task.kind)}
            data-task-status={tone}
            data-spawn-depth={depth}
          >
            <TaskIcon tone={tone} />
            <span className="sr-only">{TONE_WORD[tone]}: </span>
            <span className="status-strip-panel__title" style={depth > 0 ? { paddingLeft: `${depth * 18}px` } : undefined}>
              {depth > 0 ? <span className="status-strip-panel__branch" aria-hidden="true">└</span> : null}
              {classifyTaskCategory(task.kind) === "command" ? (
                <span className="status-strip-panel__kind" aria-label="command">$</span>
              ) : null}
              {name}
            </span>
            <span className="status-strip-panel__step" title={step || undefined}>
              {step}
            </span>
            <span className="status-strip-panel__when">{when ?? ""}</span>
          </li>
        );
      })}
    </ul>
  );
}

/**
 * How long the oldest running piece of background work has run ("15m 5s"),
 * or null under a minute or when the evidence is stale. A wait that has gone
 * on for hours is the signal a person acts on (a hung command reads the same
 * as a slow one otherwise), so the closed line says it without opening the list.
 */
export function longestRunningWork(
  delegation: SessionStateFacts["delegation"] | null | undefined,
  nowMs: number,
): string | null {
  if (!delegationEvidenceIsLive(delegation, nowMs)) return null;
  const longestMs = (delegation?.items ?? []).filter(isVisible).reduce<number | null>((longest, task) => {
    if (taskStatusTone(task) !== "running") return longest;
    const elapsed = formatTaskElapsedMs(task, nowMs, delegation);
    return elapsed !== null && (longest === null || elapsed > longest) ? elapsed : longest;
  }, null);
  return longestMs !== null && longestMs >= 60_000 ? formatTurnDuration(longestMs) : null;
}

/**
 * The BACKGROUND line of the status strip above the composer. Closed it is one
 * line of counts; Show opens a list over the bottom of the transcript (it never
 * pushes the transcript). Live state only: what finished is recorded in the
 * transcript's own rows, and this line goes away when nothing is running.
 */
export function BackgroundWorkLine({
  provider,
  delegation,
  pendingBackgroundAgentCount,
  nowMs,
  onStopAll,
  stopping = false,
  inline = false,
  countsInHeadline = false,
}: {
  delegation: SessionStateFacts["delegation"] | null | undefined;
  provider?: string | null;
  pendingBackgroundAgentCount?: number | null;
  nowMs: number;
  /** Present only when the provider's interrupt really stops this work. */
  onStopAll?: () => void;
  stopping?: boolean;
  /** Ride the right side of the NOW line instead of owning its own row. */
  inline?: boolean;
  /** The NOW line already says what is running and for how long ("Waiting on
   * 2 commands · 1 task · longest 15m"): the inline trigger keeps only what it
   * adds (failures, finished pieces, a stale report) and Show. */
  countsInHeadline?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const [confirmingStop, setConfirmingStop] = useState(false);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const panelId = useId();
  useDismiss(open, rootRef, () => {
    setOpen(false);
    setConfirmingStop(false);
  });

  const active = useMemo(() => (delegation?.items ?? []).filter(isVisible), [delegation?.items]);
  const finished = useMemo(() => finishedInBatch(delegation, active), [delegation, active]);
  const pending = pendingBackgroundAgentCount ?? 0;
  const aggregateCount = delegation && delegation.state !== "none" ? delegation.count ?? 0 : 0;
  if (active.length === 0 && pending <= 0 && aggregateCount <= 0) return null;

  const live = delegation?.state === "pending" && delegationEvidenceIsLive(delegation, nowMs);
  // The server counts the work (each piece once, a finished agent's leftover
  // command as a command) and writes the line, so it matches the session's
  // label everywhere; the local count is for a delegation without one.
  const summary =
    delegation?.summary?.trim() ||
    (active.length > 0
      ? summarizeRunningWork(active, pending)
      : pending > 0
        ? summarizeRunningWork([], pending)
        : summarizeAggregate(delegation!));
  const running = live || summary.startsWith("Last observed:") ? summary : `Last observed: ${summary}`;
  const done = finished.filter((item) => taskStatusTone(item) === "done").length;
  const failedItems = [...active, ...finished].filter((item) => taskStatusTone(item) === "failed");
  const lastSeen = formatClock(delegation?.observed_at);
  const longest = live ? longestRunningWork(delegation, nowMs) : null;
  // A count-only registry has no list to show, but its work can still be stopped.
  const canOpen = active.length > 0 || finished.length > 0 || Boolean(onStopAll);

  // The inline trigger's pieces, " · "-joined. With the counts in the NOW
  // line's headline it keeps only what that headline does not say.
  const inlineParts: ReactNode[] = [];
  if (failedItems.length > 0) {
    inlineParts.push(
      <span className="status-strip-line__failed">
        <TaskIcon tone="failed" />
        {failedItems.length} failed: {failedItems[0].description?.trim() || failedItems[0].id}
      </span>,
    );
  }
  if (!countsInHeadline) {
    inlineParts.push(<span className="status-strip-line__main">{running}</span>);
    if (longest) {
      inlineParts.push(
        <span className="status-strip-line__muted" data-testid="session-background-work-longest">
          longest {longest}
        </span>,
      );
    }
  }
  if (done > 0) inlineParts.push(<span className="status-strip-line__muted">{done} done</span>);
  if (!live && lastSeen) inlineParts.push(<span className="status-strip-line__muted">no update since {lastSeen}</span>);

  const toggle = () => {
    if (!canOpen) return;
    setOpen((prev) => !prev);
    setConfirmingStop(false);
  };

  return (
    <div
      ref={rootRef}
      className={`status-strip-bg${inline ? " status-strip-bg--inline" : ""}${open ? " is-open" : ""}`}
      data-testid="session-background-work"
    >
      {open ? (
        <div className="status-strip-panel" id={panelId} role="region" aria-label="Background work">
          <div className="status-strip-panel__head">
            <span className="status-strip-panel__heading">Background</span>
            <span className="status-strip-panel__summary">
              {running}
              {!live && lastSeen ? <span className="status-strip-line__muted"> · no update since {lastSeen}</span> : null}
            </span>
            {live && onStopAll ? (
              confirmingStop ? (
                <>
                  <button
                    type="button"
                    className="status-strip-btn status-strip-btn--danger"
                    data-testid="session-background-stop-confirm"
                    disabled={stopping}
                    onClick={() => {
                      setConfirmingStop(false);
                      onStopAll();
                    }}
                  >
                    {stopping ? "Stopping" : "Stop all of it"}
                  </button>
                  <button type="button" className="status-strip-btn" onClick={() => setConfirmingStop(false)}>
                    Cancel
                  </button>
                </>
              ) : (
                <button
                  type="button"
                  className="status-strip-btn"
                  data-testid="session-background-stop"
                  disabled={stopping}
                  onClick={() => setConfirmingStop(true)}
                >
                  Stop background work
                </button>
              )
            ) : null}
            <button type="button" className="status-strip-btn status-strip-panel__hide" onClick={toggle}>
              Hide
            </button>
          </div>
          {live && provider === "claude" && delegation?.state === "pending" && (delegation.kinds?.shell ?? 0) > 0 ? (
            <p className="status-strip-panel__empty">When a command finishes, Claude can resume automatically if the session is still connected.</p>
          ) : null}
          {active.length > 0 || finished.length > 0 ? (
            <BackgroundWorkRows
              delegation={delegation}
              active={active}
              finished={finished}
              nowMs={nowMs}
              live={live}
              onNavigate={() => setOpen(false)}
            />
          ) : (
            <p className="status-strip-panel__empty">The provider reports how many, not which.</p>
          )}
        </div>
      ) : null}
      {inline ? (
        <button
          type="button"
          className={`status-strip-bg__trigger${live ? "" : " is-stale"}`}
          data-testid="session-background-work-toggle"
          aria-expanded={canOpen ? open : undefined}
          aria-controls={open ? panelId : undefined}
          disabled={!canOpen}
          onClick={toggle}
        >
          <span className="status-strip-bg__summary" data-testid="session-background-work-summary">
            {inlineParts.map((part, index) => (
              <Fragment key={index}>
                {index > 0 ? <span className="status-strip-line__sep"> · </span> : null}
                {part}
              </Fragment>
            ))}
          </span>
          {canOpen ? <span className="status-strip-bg__action">{open ? "Hide" : "Show"}</span> : null}
        </button>
      ) : (
        <button
          type="button"
          className={`status-strip-line${live ? "" : " is-stale"}`}
          data-testid="session-background-work-toggle"
          aria-expanded={canOpen ? open : undefined}
          aria-controls={open ? panelId : undefined}
          disabled={!canOpen}
          onClick={toggle}
        >
          <span className="status-strip-line__label">Background</span>
          <span className="status-strip-line__text" data-testid="session-background-work-summary">
            {failedItems.length > 0 ? (
              <>
                <span className="status-strip-line__failed">
                  <TaskIcon tone="failed" />
                  {failedItems.length} failed: {failedItems[0].description?.trim() || failedItems[0].id}
                </span>
                <span className="status-strip-line__sep"> · </span>
              </>
            ) : null}
            <span className="status-strip-line__main">{running}</span>
            {longest ? (
              <span className="status-strip-line__muted" data-testid="session-background-work-longest">
                {" "}
                · longest {longest}
              </span>
            ) : null}
            {done > 0 ? <span className="status-strip-line__muted"> · {done} done</span> : null}
            {!live && lastSeen ? <span className="status-strip-line__muted"> · no update since {lastSeen}</span> : null}
          </span>
          {canOpen ? <span className="status-strip-line__action">{open ? "Hide" : "Show"}</span> : null}
        </button>
      )}
    </div>
  );
}
