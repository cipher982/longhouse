import { type Ref, useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import type { SessionChecklist, SessionChecklistItem } from "@/shared/api/agents";
import { type PlanStepStatus, normalizePlanStatus } from "@/shared/session/model/planSteps";
import "./chat/session-chat.css";

// Remember expand/collapse per session while navigating around the app.
const expandedBySession = new Map<string, boolean>();

type StepStatus = PlanStepStatus;
const normalizeStatus = normalizePlanStatus;

const STATUS_WORD: Record<StepStatus, string> = {
  completed: "done",
  in_progress: "in progress",
  pending: "not started",
  skipped: "skipped",
  failed: "failed",
};

function stepLabel(item: SessionChecklistItem, status: StepStatus): string {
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

/**
 * The agent's plan for the turn, in the composer dock. Collapsed it is one
 * line and a segmented track (one segment per step) so progress reads without
 * opening it; expanded it is a stepper. In-progress steps only animate while
 * the session is running (the parent composer's --running class). A finished
 * plan folds to one muted line ("All 4 done") until the next turn retires it.
 */
export function SessionChecklistStrip({
  checklist,
  sessionId,
}: {
  checklist: SessionChecklist | null | undefined;
  sessionId: string;
}) {
  const [expanded, setExpanded] = useState<boolean>(() => expandedBySession.get(sessionId) ?? false);
  const listId = useId();

  const listRef = useRef<HTMLOListElement>(null);

  useEffect(() => {
    setExpanded(expandedBySession.get(sessionId) ?? false);
  }, [sessionId]);

  // A plan that just finished folds to its one line; it stays open only if
  // the reader opens it again.
  const planState = checklist?.state;
  useEffect(() => {
    if (planState !== "complete") return;
    expandedBySession.set(sessionId, false);
    setExpanded(false);
  }, [planState, sessionId]);

  // Opening a long plan shows the step being worked on, not the top of the list.
  useLayoutEffect(() => {
    const list = listRef.current;
    if (!expanded || !list) return;
    const current = list.querySelector<HTMLElement>(".session-plan__step--in_progress, .session-plan__step--pending");
    if (current) list.scrollTop = Math.max(0, current.offsetTop - list.offsetTop - list.clientHeight / 3);
  }, [expanded, sessionId]);

  if (!isChecklistVisible(checklist)) {
    return null;
  }

  const steps = checklist.items.map((item) => ({ item, status: normalizeStatus(item.status) }));
  const total = checklist.counts?.total ?? steps.length;
  const done = checklist.counts?.done ?? steps.filter((s) => s.status === "completed").length;
  const running = steps.filter((s) => s.status === "in_progress");
  const isComplete = checklist.state === "complete";
  const failed = steps.some((s) => s.status === "failed");

  const progressLabel = isComplete ? `All ${total} done` : `${done} of ${total} done`;
  const currentLabel = isComplete || expanded
    ? null
    : running.length > 0
      ? stepLabel(running[0].item, "in_progress")
      : checklist.current_title?.trim() || null;
  const moreRunning = isComplete || expanded ? 0 : Math.max(0, running.length - 1);

  const toggle = () => {
    setExpanded((prev) => {
      const next = !prev;
      expandedBySession.set(sessionId, next);
      return next;
    });
  };

  return (
    <div
      className={[
        "session-plan",
        expanded ? "is-expanded" : "",
        isComplete ? "is-complete" : "",
        failed ? "has-failed" : "",
      ]
        .filter(Boolean)
        .join(" ")}
      data-testid="session-checklist-strip"
    >
      <button
        type="button"
        className="session-plan__summary"
        data-testid="session-checklist-toggle"
        aria-expanded={expanded}
        aria-controls={listId}
        onClick={toggle}
      >
        <span className="session-plan__head">
          <span className="session-plan__label">Plan</span>
          <span className="session-plan__progress">{progressLabel}</span>
          {currentLabel ? (
            <span className="session-plan__current" title={currentLabel}>
              <span className="session-plan__current-mark" aria-hidden="true" />
              <span className="session-plan__current-text">{currentLabel}</span>
            </span>
          ) : null}
          {moreRunning > 0 ? (
            <span className="session-plan__more" title={running.slice(1).map((s) => stepLabel(s.item, s.status)).join("\n")}>
              +{moreRunning}
              <span className="session-plan__more-word"> running</span>
            </span>
          ) : null}
          <span className={`session-plan__chev${expanded ? " is-open" : ""}`} aria-hidden="true">
            <svg viewBox="0 0 12 12" width="10" height="10">
              <path d="M3 4.5 6 7.5l3-3" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
            </svg>
          </span>
        </span>
        {expanded || isComplete ? null : (
          <span className="session-plan__track" aria-hidden="true">
            {steps.map(({ item, status }, idx) => (
              <span
                key={item.id ?? `${idx}:${item.title}`}
                className={`session-plan__seg session-plan__seg--${status}`}
                title={`${idx + 1}. ${stepLabel(item, status)} (${STATUS_WORD[status]})`}
              />
            ))}
          </span>
        )}
      </button>

      {expanded ? (
        <PlanStepList
          id={listId}
          listRef={listRef}
          items={checklist.items}
          explanation={checklist.explanation}
          truncated={checklist.truncated}
          testId="session-checklist-list"
        />
      ) : null}
    </div>
  );
}

/** The plan as a stepper on a rail: the dock's open view and a plan call's detail in the transcript. */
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
