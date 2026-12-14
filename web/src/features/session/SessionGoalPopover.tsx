import { useEffect, useId, useRef, useState } from "react";
import type { SessionChecklist, SessionGoal } from "@/shared/api/agents";
import { useHeartbeat } from "@/shared/hooks/useHeartbeat";
import { useDismiss } from "@/shared/hooks/useDismiss";
import { parseUTC } from "@/shared/lib/dateUtils";
import {
  formatGoalDuration,
  goalEndActionForProvider,
} from "@/shared/session/slashCommands";
import {
  isChecklistVisible,
  PlanPips,
  PlanStepList,
  summarizePlan,
} from "./SessionPlan";
import "./session-workspace.css";

function compactTokens(count: number): string {
  if (count >= 1_000_000) return `${(count / 1_000_000).toFixed(1).replace(/\.0$/, "")}M`;
  if (count >= 1_000) return `${Math.round(count / 1_000)}k`;
  return String(count);
}

/** Elapsed seconds for an active goal: provider's own count, else wall clock since `goal.at`. */
export function goalElapsedSeconds(
  goal: SessionGoal | null | undefined,
  nowMs?: number,
): number | null {
  if (!goal) return null;
  if (typeof goal.time_used_seconds === "number" && goal.time_used_seconds > 0) {
    return goal.time_used_seconds;
  }
  if (typeof nowMs === "number" && goal.at) {
    const startedMs = parseUTC(goal.at).getTime();
    if (Number.isFinite(startedMs) && nowMs >= startedMs) {
      return Math.floor((nowMs - startedMs) / 1000);
    }
  }
  return null;
}

/** Status, time and token spend, e.g. "active · 16m · 98k tokens of 500k". */
export function goalProgressLabel(
  goal: SessionGoal,
  options?: { nowMs?: number; turns?: number | null },
): string {
  const parts: string[] = [];
  const statusText = goal.status.replace(/_/g, " ");
  if (statusText !== "active" || (!options?.nowMs && !options?.turns)) {
    parts.push(statusText);
  }
  const elapsed = goalElapsedSeconds(goal, options?.nowMs);
  if (elapsed !== null && elapsed > 0) {
    parts.push(formatGoalDuration(elapsed));
  }
  if (typeof options?.turns === "number" && options.turns > 0) {
    parts.push(`${options.turns} ${options.turns === 1 ? "turn" : "turns"}`);
  }
  if (typeof goal.tokens_used === "number" && goal.tokens_used > 0) {
    const budget =
      typeof goal.token_budget === "number" && goal.token_budget > 0
        ? ` of ${compactTokens(goal.token_budget)}`
        : "";
    parts.push(`${compactTokens(goal.tokens_used)} tokens${budget}`);
  }
  return parts.length > 0 ? parts.join(" · ") : statusText;
}

/**
 * The goal the agent is working toward (Codex, OMP or Antigravity `/goal`),
 * as one header chip: ring, "Goal", elapsed, plan pips and count. Clicking
 * opens the full objective, the plan steps, and an honest per-provider
 * "End goal" action. The goal lives with the session title; the dock above
 * the composer stays live state only.
 */
export function SessionGoalPopover({
  goal,
  checklist = null,
  sessionId,
  provider = null,
  nowMs,
  turns = null,
  onEndGoal,
}: {
  goal: SessionGoal | null | undefined;
  checklist?: SessionChecklist | null;
  sessionId: string;
  provider?: string | null;
  nowMs?: number;
  turns?: number | null;
  onEndGoal?: (text: string) => Promise<void> | void;
}) {
  const [open, setOpen] = useState(false);
  const [endingGoalKey, setEndingGoalKey] = useState<string | null>(null);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const bodyId = useId();
  const goalKey = goal ? `${sessionId}:${goal.at}:${goal.objective}` : null;
  const isEnding = endingGoalKey !== null && endingGoalKey === goalKey;

  useHeartbeat(isEnding);
  useDismiss(open, rootRef, () => setOpen(false));

  useEffect(() => {
    setOpen(false);
    setEndingGoalKey(null);
  }, [sessionId, goalKey]);

  if (!goal?.objective?.trim()) return null;

  const objective = goal.objective.trim();
  const endAction = goalEndActionForProvider(provider);
  const elapsed = goalElapsedSeconds(goal, nowMs);
  const elapsedLabel = elapsed && elapsed > 0 ? formatGoalDuration(elapsed) : null;
  const progress = goalProgressLabel(goal, { nowMs, turns });
  const visibleChecklist = isChecklistVisible(checklist) ? checklist : null;
  const plan = summarizePlan(visibleChecklist);

  const handleEndGoal = async () => {
    if (!onEndGoal || isEnding || !goalKey) return;
    setEndingGoalKey(goalKey);
    try {
      await onEndGoal(endAction.text);
    } catch {
      setEndingGoalKey(null);
    }
  };

  return (
    <div className="session-goal-anchor" ref={rootRef}>
      <button
        type="button"
        className={`session-header-goal-chip${open ? " is-open" : ""}`}
        data-testid="session-header-goal-chip"
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-controls={open ? bodyId : undefined}
        title={objective}
        onClick={() => setOpen((prev) => !prev)}
      >
        <span className="session-goal-ring" aria-hidden="true" />
        <span className="session-header-goal-chip__label">Goal</span>
        {elapsedLabel ? <span className="session-header-goal-chip__time">{elapsedLabel}</span> : null}
        {plan ? (
          <>
            <PlanPips checklist={visibleChecklist} />
            <span className="session-header-goal-chip__plan" data-testid="session-goal-plan-count">
              {plan.countLabel}
            </span>
          </>
        ) : null}
        <span className="session-header-goal-chip__chev" aria-hidden="true">
          ▾
        </span>
      </button>
      {open ? (
        <div
          id={bodyId}
          className="session-goal-popover"
          role="dialog"
          aria-label="Goal and plan"
          data-testid="session-goal-popover"
        >
          <div className="session-goal-popover__head">
            <span className="session-goal-ring" aria-hidden="true" />
            <span className="session-goal-popover__title">Goal</span>
            <span className="session-goal-popover__progress" data-testid="session-goal-progress">
              {progress}
            </span>
          </div>
          <div className="session-goal-popover__objective" data-testid="session-goal-objective">
            {objective}
          </div>
          {plan && visibleChecklist ? (
            <>
              <div className="session-goal-popover__plan-head">
                <span className="session-goal-popover__plan-label">Plan</span>
                <span className="session-goal-popover__plan-progress">{plan.progressLabel}</span>
                {plan.currentLabel ? (
                  <span className="session-goal-popover__plan-current" title={plan.currentLabel}>
                    {plan.currentLabel}
                  </span>
                ) : null}
              </div>
              <PlanStepList
                items={visibleChecklist.items}
                explanation={visibleChecklist.explanation}
                truncated={visibleChecklist.truncated}
                testId="session-goal-plan-list"
              />
            </>
          ) : null}
          {onEndGoal ? (
            isEnding ? (
              <div className="session-goal-popover__pending" role="status" data-testid="session-goal-ending">
                <span className="session-goal-popover__spin" aria-hidden="true" />
                <span className="session-goal-popover__pending-text">{endAction.pendingLabel}</span>
              </div>
            ) : (
              <div className="session-goal-popover__foot">
                <button
                  type="button"
                  className="session-goal-popover__end-btn"
                  data-testid="session-goal-end-btn"
                  title={endAction.title}
                  onClick={() => void handleEndGoal()}
                >
                  {endAction.buttonLabel}
                </button>
              </div>
            )
          ) : null}
        </div>
      ) : null}
    </div>
  );
}
