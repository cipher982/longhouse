import type { Ref } from "react";
import type { SessionChecklist, SessionChecklistItem } from "@/shared/api/agents";
import { type PlanStepStatus, normalizePlanStatus } from "@/shared/session/model/planSteps";

type StepStatus = PlanStepStatus;
const normalizeStatus = normalizePlanStatus;

const STATUS_WORD: Record<StepStatus, string> = {
  completed: "done",
  in_progress: "in progress",
  pending: "not started",
  skipped: "skipped",
  failed: "failed",
};

export function stepLabel(item: SessionChecklistItem, status: StepStatus): string {
  return (status === "in_progress" && item.active_title?.trim()) || item.title;
}

function StepNode({ status, index }: { status: StepStatus; index: number }) {
  return (
    <span className={`session-plan__node session-plan__node--${status}`} aria-hidden="true">
      {status === "completed" ? (
        <svg viewBox="0 0 12 12" width="9" height="9">
          <path d="M2.5 6.2 5 8.6l4.6-5.2" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
        </svg>
      ) : status === "failed" ? (
        <svg viewBox="0 0 12 12" width="8" height="8">
          <path d="M3 3l6 6M9 3 3 9" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
        </svg>
      ) : status === "skipped" ? (
        <svg viewBox="0 0 12 12" width="8" height="8">
          <path d="M3 6h6" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
        </svg>
      ) : status === "in_progress" ? (
        <span className="session-plan__node-core" />
      ) : (
        <span className="session-plan__node-index">{index + 1}</span>
      )}
    </span>
  );
}

export function isChecklistVisible(checklist: SessionChecklist | null | undefined): checklist is SessionChecklist {
  if (!checklist) return false;
  if (checklist.state === "stale") return false;
  return Array.isArray(checklist.items) && checklist.items.length > 0;
}

export interface SessionPlanSummary {
  steps: { item: SessionChecklistItem; status: StepStatus }[];
  total: number;
  done: number;
  isComplete: boolean;
  failed: boolean;
  progressLabel: string;
  countLabel: string;
  currentLabel: string | null;
  running: { item: SessionChecklistItem; status: StepStatus }[];
  moreRunning: number;
}

/** One reading of a plan checklist for the goal popover's pips and steps. */
export function summarizePlan(checklist: SessionChecklist | null | undefined): SessionPlanSummary | null {
  if (!isChecklistVisible(checklist)) return null;
  const steps = checklist.items.map((item) => ({ item, status: normalizeStatus(item.status) }));
  const total = checklist.counts?.total ?? steps.length;
  const done = checklist.counts?.done ?? steps.filter((s) => s.status === "completed").length;
  const running = steps.filter((s) => s.status === "in_progress");
  const isComplete = checklist.state === "complete";
  const failed = steps.some((s) => s.status === "failed");
  const progressLabel = isComplete ? `All ${total} done` : `${done} of ${total} done`;
  const currentLabel = isComplete
    ? null
    : running.length > 0
      ? stepLabel(running[0].item, "in_progress")
      : checklist.current_title?.trim() || null;
  return {
    steps,
    total,
    done,
    isComplete,
    failed,
    progressLabel,
    countLabel: `${done}/${total}`,
    currentLabel,
    running,
    moreRunning: isComplete ? 0 : Math.max(0, running.length - 1),
  };
}

/** The plan as compact pips for the header goal chip; the popover lists the steps. */
export function PlanPips({
  checklist,
  className,
}: {
  checklist: SessionChecklist | null | undefined;
  className?: string;
}) {
  const plan = summarizePlan(checklist);
  if (!plan) return null;
  return (
    <span
      className={`session-plan-pips${className ? ` ${className}` : ""}`}
      data-testid="session-goal-plan-pips"
      aria-hidden="true"
    >
      {plan.steps.map(({ item, status }, idx) => (
        <span
          key={item.id ?? `${idx}:${item.title}`}
          className={`session-plan__seg session-plan__seg--${status}`}
          title={`${idx + 1}. ${stepLabel(item, status)} (${STATUS_WORD[status]})`}
        />
      ))}
    </span>
  );
}

/** The plan as a stepper on a rail: the goal popover and a plan call's detail in the transcript. */
export function PlanStepList({
  items,
  explanation,
  truncated,
  id,
  listRef,
  testId,
  inline = false,
}: {
  items: SessionChecklistItem[];
  explanation?: string | null;
  truncated?: boolean;
  id?: string;
  listRef?: Ref<HTMLOListElement>;
  testId?: string;
  inline?: boolean;
}) {
  let lastGroup: string | null = null;
  return (
    <ol
      id={id}
      ref={listRef}
      className={`session-plan__steps${inline ? " session-plan__steps--inline" : ""}`}
      data-testid={testId}
    >
      {explanation ? <li className="session-plan__note">{explanation}</li> : null}
      {items.map((item, idx) => {
        const status = normalizeStatus(item.status);
        const group = item.group?.trim() || null;
        const showGroup = group !== null && group !== lastGroup;
        if (group !== null) lastGroup = group;
        return (
          <li
            key={item.id ?? `${idx}:${item.title}`}
            className={`session-plan__step session-plan__step--${status}`}
            aria-label={`${stepLabel(item, status)}, ${STATUS_WORD[status]}`}
          >
            {showGroup ? <div className="session-plan__group">{group}</div> : null}
            <div className="session-plan__step-row">
              <StepNode status={status} index={idx} />
              <span className="session-plan__title">{stepLabel(item, status)}</span>
            </div>
          </li>
        );
      })}
      {truncated ? <li className="session-plan__note">More steps not shown</li> : null}
    </ol>
  );
}
