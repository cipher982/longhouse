import { useEffect, useId, useState } from "react";
import type { SessionGoal } from "@/shared/api/agents";
import { useHeartbeat } from "@/shared/hooks/useHeartbeat";
import { parseUTC } from "@/shared/lib/dateUtils";
import {
  formatGoalDuration,
  goalEndActionForProvider,
} from "@/shared/session/slashCommands";
import "./chat/session-chat.css";

const expandedBySession = new Map<string, boolean>();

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
 * rendered as a gold-accented bar above the composer with time, turns, an
 * expand toggle for the full objective, and an honest per-provider "End goal"
 * action.
 */
export function SessionGoalStrip({
  goal,
  sessionId,
  provider = null,
  nowMs,
  turns = null,
  onEndGoal,
}: {
  goal: SessionGoal | null | undefined;
  sessionId: string;
  provider?: string | null;
  nowMs?: number;
  turns?: number | null;
  onEndGoal?: (text: string) => Promise<void> | void;
}) {
  const [expanded, setExpanded] = useState<boolean>(() => expandedBySession.get(sessionId) ?? false);
  const [endingGoalKey, setEndingGoalKey] = useState<string | null>(null);
  const bodyId = useId();
  const goalKey = goal ? `${sessionId}:${goal.at}:${goal.objective}` : null;
  const isEnding = endingGoalKey !== null && endingGoalKey === goalKey;
  useHeartbeat(isEnding);

  useEffect(() => {
    setExpanded(expandedBySession.get(sessionId) ?? false);
  }, [sessionId]);

  useEffect(() => {
    if (!goalKey) setEndingGoalKey(null);
  }, [goalKey]);

  if (!goal?.objective?.trim()) return null;

  const objective = goal.objective.trim();
  const endAction = goalEndActionForProvider(provider);
  const progress = goalProgressLabel(goal, { nowMs, turns });
  const toggle = () => {
    setExpanded((prev) => {
      const next = !prev;
      expandedBySession.set(sessionId, next);
      return next;
    });
  };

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
    <div
      className={`session-goal-bar${expanded ? " is-expanded" : ""}${isEnding ? " is-ending" : ""}`}
      data-testid="session-goal-strip"
      data-goal-ending={isEnding ? "true" : undefined}
    >
      <div className="session-goal-bar__row">
        {isEnding ? (
          <div className="session-goal-bar__pending" role="status" data-testid="session-goal-ending">
            <span className="session-goal-bar__spin" aria-hidden="true" />
            <span className="session-goal-bar__pending-text">{endAction.pendingLabel}</span>
          </div>
        ) : (
          <>
            <button
              type="button"
              className="session-goal-bar__summary"
              data-testid="session-goal-toggle"
              aria-expanded={expanded}
              aria-controls={bodyId}
              onClick={toggle}
            >
              <span className="session-goal-ring" aria-hidden="true" />
              <span className="session-goal-bar__label">Goal</span>
              {expanded ? null : (
                <span className="session-goal-bar__text" title={objective}>
                  {objective}
                </span>
              )}
              <span className="session-goal-bar__meta" data-testid="session-goal-progress">
                {progress}
              </span>
            </button>
            {onEndGoal ? (
              <button
                type="button"
                className="session-goal-bar__end-btn"
                data-testid="session-goal-end-btn"
                title={endAction.title}
                onClick={() => void handleEndGoal()}
              >
                {endAction.buttonLabel}
              </button>
            ) : null}
          </>
        )}
      </div>
      {expanded && !isEnding ? (
        <div id={bodyId} className="session-goal__objective" data-testid="session-goal-objective">
          {objective}
        </div>
      ) : null}
    </div>
  );
}
