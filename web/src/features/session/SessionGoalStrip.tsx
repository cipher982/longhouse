import { useEffect, useId, useState } from "react";
import type { SessionGoal } from "@/shared/api/agents";
import "./chat/session-chat.css";

const expandedBySession = new Map<string, boolean>();

function compactTokens(count: number): string {
  if (count >= 1_000_000) return `${(count / 1_000_000).toFixed(1).replace(/\.0$/, "")}M`;
  if (count >= 1_000) return `${Math.round(count / 1_000)}k`;
  return String(count);
}

function compactDuration(seconds: number): string {
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  return `${hours}h ${minutes % 60}m`;
}

/** Status, time and token spend, e.g. "active · 16m · 98k tokens of 500k". */
export function goalProgressLabel(goal: SessionGoal): string {
  const parts = [goal.status.replace(/_/g, " ")];
  if (typeof goal.time_used_seconds === "number" && goal.time_used_seconds > 0) {
    parts.push(compactDuration(goal.time_used_seconds));
  }
  if (typeof goal.tokens_used === "number" && goal.tokens_used > 0) {
    const budget = typeof goal.token_budget === "number" && goal.token_budget > 0
      ? ` of ${compactTokens(goal.token_budget)}`
      : "";
    parts.push(`${compactTokens(goal.tokens_used)} tokens${budget}`);
  }
  return parts.join(" · ");
}

/**
 * The goal the agent is working toward (OMP `/goal` mode), in the composer
 * dock above the plan. Collapsed it is one line; open it shows the whole
 * objective.
 */
export function SessionGoalStrip({
  goal,
  sessionId,
}: {
  goal: SessionGoal | null | undefined;
  sessionId: string;
}) {
  const [expanded, setExpanded] = useState<boolean>(() => expandedBySession.get(sessionId) ?? false);
  const bodyId = useId();

  useEffect(() => {
    setExpanded(expandedBySession.get(sessionId) ?? false);
  }, [sessionId]);

  if (!goal?.objective?.trim()) return null;

  const objective = goal.objective.trim();
  const toggle = () => {
    setExpanded((prev) => {
      const next = !prev;
      expandedBySession.set(sessionId, next);
      return next;
    });
  };

  return (
    <div className={`session-plan session-goal${expanded ? " is-expanded" : ""}`} data-testid="session-goal-strip">
      <button
        type="button"
        className="session-plan__summary"
        data-testid="session-goal-toggle"
        aria-expanded={expanded}
        aria-controls={bodyId}
        onClick={toggle}
      >
        <span className="session-plan__head">
          <span className="session-plan__label">Goal</span>
          <span className="session-plan__progress" data-testid="session-goal-progress">
            {goalProgressLabel(goal)}
          </span>
          {expanded ? null : (
            <span className="session-plan__current" title={objective}>
              <span className="session-plan__current-text">{objective}</span>
            </span>
          )}
          <span className={`session-plan__chev${expanded ? " is-open" : ""}`} aria-hidden="true">
            <svg viewBox="0 0 12 12" width="10" height="10">
              <path d="M3 4.5 6 7.5l3-3" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
            </svg>
          </span>
        </span>
      </button>
      {expanded ? (
        <div id={bodyId} className="session-goal__objective" data-testid="session-goal-objective">
          {objective}
        </div>
      ) : null}
    </div>
  );
}
