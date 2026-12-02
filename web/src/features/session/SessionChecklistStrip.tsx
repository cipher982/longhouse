import { useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import type { SessionChecklist, SessionChecklistItem } from "@/shared/api/agents";

// Remember expand/collapse per session while navigating around the app.
const expandedBySession = new Map<string, boolean>();

type StepStatus = "completed" | "in_progress" | "pending" | "skipped" | "failed";

function normalizeStatus(raw: string): StepStatus {
  const s = (raw || "").trim().toLowerCase();
  if (s === "completed" || s === "done" || s === "complete") return "completed";
  if (s === "in_progress" || s === "in-progress" || s === "running" || s === "active") return "in_progress";
  if (s === "skipped" || s === "cancelled" || s === "canceled") return "skipped";
  if (s === "failed" || s === "error") return "failed";
  return "pending";
}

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
 * the session is running (the parent composer's --running class).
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

  let lastGroup: string | null = null;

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
        {expanded ? null : (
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
        <ol id={listId} ref={listRef} className="session-plan__steps" data-testid="session-checklist-list">
          {checklist.explanation ? <li className="session-plan__note">{checklist.explanation}</li> : null}
          {steps.map(({ item, status }, idx) => {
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
          {checklist.truncated ? <li className="session-plan__note">More steps not shown</li> : null}
        </ol>
      ) : null}
    </div>
  );
}
