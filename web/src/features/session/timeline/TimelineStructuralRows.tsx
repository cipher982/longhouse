import { memo, useState } from "react";
import type { AgentEvent, AgentEventTurnEnd, AgentTurnUsage } from "@/shared/api/agents";
import type { TimelineAction, TimelineSeam } from "@/shared/session/model";
import {
  formatCompactTokens,
  formatContinuationStamp,
  formatTime,
  formatTurnEndPresentation,
  describeCompaction,
} from "@/shared/session/model";
import { formatGoalDuration } from "@/shared/session/slashCommands";
import { MarkdownBody } from "../MarkdownBody";
import { useDetailsMode } from "../detailsMode";
import { formatSessionCost } from "../sessionHeaderState";

export const SeamRow = memo(function SeamRow({ seam }: { seam: TimelineSeam }) {
  return (
    <div id={`seam-${seam.key}`} className="tl-seam" data-testid="session-timeline-seam">
      <div className="tl-seam__rule" />
      <div className="tl-seam__body">
        <span className="tl-seam__label">{seam.label}</span>
        <span className="tl-seam__description">{seam.description}</span>
      </div>
      <div className="tl-seam__stamp">{formatContinuationStamp(seam.timestamp)}</div>
    </div>
  );
});

/**
 * A compaction as one divider: what happened, what the provider reported
 * (trigger, tokens before → after, duration), and, when the provider wrote
 * one, the summary the agent resumed from behind a toggle.
 */
export const CompactionRow = memo(function CompactionRow({
  event,
  parts,
}: {
  event: AgentEvent;
  parts?: AgentEvent[];
}) {
  const { title, detail, derivedNote, micro, summary } = describeCompaction(event, parts);
  const [open, setOpen] = useState(false);
  const bodyId = `compaction-summary-${event.id}`;
  return (
    <div
      id={`event-${event.id}`}
      className={`tl-seam tl-seam--compaction${micro ? " tl-compaction" : ""}`}
      data-testid="session-compaction-boundary"
    >
      <div className="tl-seam__rule" />
      <div className={micro ? "tl-compaction__body" : "tl-seam__body"}>
        <span className={`tl-seam__label${micro ? " tl-compaction__label" : ""}`}>{title}</span>
        {detail ? (
          <span
            className={`tl-seam__description${micro ? " tl-compaction__detail" : ""}`}
            title={derivedNote ?? undefined}
          >
            {detail}
          </span>
        ) : null}
        {summary ? (
          <button
            type="button"
            className="tl-compaction__toggle"
            aria-expanded={open}
            aria-controls={bodyId}
            data-testid="session-compaction-summary-toggle"
            onClick={() => setOpen((value) => !value)}
          >
            {open ? "Hide summary" : "Summary the agent continued from"}
          </button>
        ) : null}
      </div>
      <div className={micro ? "tl-compaction__stamp" : "tl-seam__stamp"} title={formatTime(event.timestamp)}>
        {formatContinuationStamp(event.timestamp)}
      </div>
      {summary && open ? (
        <div id={bodyId} className="tl-compaction__summary" data-testid="session-compaction-summary">
          <MarkdownBody content={summary} />
        </div>
      ) : null}
      <div className="tl-seam__rule" />
    </div>
  );
});

export function ActionRow({ action }: { action: TimelineAction }) {
  const provider = action.action.provider || null;
  return (
    <div
      id={`action-${action.action.event_id ?? action.key}`}
      className="tl-system-action"
      data-testid="session-timeline-action"
      data-row-kind="action"
      aria-label={action.label}
    >
      <span className="tl-system-action__rule" />
      <span className="tl-system-action__label">{action.label}</span>
      {provider ? <span className="tl-system-action__provider">{provider}</span> : null}
      <span className="tl-system-action__time">{formatTime(action.timestamp)}</span>
    </div>
  );
}

function turnUsageParts(usage: AgentTurnUsage): string[] {
  const parts: string[] = [];
  if (usage.input_tokens) parts.push(`${formatCompactTokens(usage.input_tokens)} new in`);
  if (usage.cache_read_input_tokens) parts.push(`${formatCompactTokens(usage.cache_read_input_tokens)} cached`);
  if (usage.cache_creation_input_tokens) {
    parts.push(`${formatCompactTokens(usage.cache_creation_input_tokens)} cache write`);
  }
  if (usage.output_tokens) parts.push(`${formatCompactTokens(usage.output_tokens)} out`);
  const cost = formatSessionCost(usage.cost_usd);
  if (cost) parts.push(cost);
  return parts;
}

function turnUsageRows(usage: AgentTurnUsage): Array<[string, string]> {
  const rows: Array<[string, string]> = [];
  const model = [usage.model, usage.effort].filter(Boolean).join(" · ");
  if (model) rows.push(["Model", model]);
  if (usage.calls) rows.push(["Model calls", `${usage.calls} ${usage.calls === 1 ? "call" : "calls"}`]);
  if (usage.input_tokens) rows.push(["Input", `${formatCompactTokens(usage.input_tokens)} new`]);
  if (usage.cache_read_input_tokens) {
    rows.push(["Cache read", formatCompactTokens(usage.cache_read_input_tokens)]);
  }
  if (usage.cache_creation_input_tokens) {
    rows.push(["Cache write", formatCompactTokens(usage.cache_creation_input_tokens)]);
  }
  if (usage.output_tokens) rows.push(["Output", formatCompactTokens(usage.output_tokens)]);
  if (usage.thinking_tokens) rows.push(["Thinking", formatCompactTokens(usage.thinking_tokens)]);
  if (usage.context_tokens) {
    rows.push([
      "Context",
      usage.context_window
        ? `${formatCompactTokens(usage.context_tokens)} / ${formatCompactTokens(usage.context_window)}`
        : formatCompactTokens(usage.context_tokens),
    ]);
  }
  const cost = formatSessionCost(usage.cost_usd);
  if (cost) rows.push(["Cost", cost]);
  return rows;
}

export function TurnEndRow({ turnEnd }: { turnEnd: AgentEventTurnEnd | null | undefined }) {
  const detailsMode = useDetailsMode();
  const [usageOpen, setUsageOpen] = useState(false);
  if (!turnEnd) return null;
  // The footer is the record of the moment the turn ended; what runs now is the status strip's.
  const formatted = formatTurnEndPresentation(turnEnd);
  const text = [formatted.label, formatted.doneAt].filter(Boolean).join(" · ");
  const details = formatted.tone === "pending" ? turnEnd.pending_background?.details : null;
  if (details?.length) {
    return (
      <div className="tl-turn-end tl-turn-end--pending" data-testid="session-turn-end"
        data-turn-outcome={turnEnd.outcome ?? "completed"} data-turn-tone="pending">
        <details>
          <summary>{text}</summary>
          {details.map((line, index) => <div key={index}>{line}</div>)}
        </details>
      </div>
    );
  }
  const modifier =
    formatted.tone === "error"
      ? " tl-turn-end--error"
      : formatted.tone === "stopped"
        ? " tl-turn-end--stopped"
        : formatted.tone === "pending"
          ? " tl-turn-end--pending"
          : "";
  const usage = detailsMode.enabled ? turnEnd.usage : null;
  const usageParts = usage ? turnUsageParts(usage) : [];
  if (usage && usageParts.length > 0) {
    const rows = turnUsageRows(usage);
    return (
      <div
        className={`tl-turn-end${modifier} tl-turn-end--usage`}
        data-testid="session-turn-end"
        data-turn-outcome={turnEnd.outcome ?? "completed"}
        data-turn-tone={formatted.tone}
      >
        <span className="tl-turn-end__icon" aria-hidden="true">
          <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round">
            {formatted.tone === "error" || formatted.tone === "stopped" ? (
              <path d="M3 3l6 6M9 3l-6 6" />
            ) : (
              <path d="M2.5 6.3 5 8.8l4.5-5.6" />
            )}
          </svg>
        </span>
        <span className="tl-turn-end__text">{text}</span>
        <button
          type="button"
          className="tl-turn-end__usage-toggle"
          aria-expanded={usageOpen}
          data-testid="session-turn-usage"
          title="Turn token and timing details"
          onClick={() => setUsageOpen((open) => !open)}
        >
          <span>{usageParts.join(" · ")}</span>
          <span className="tl-turn-end__usage-chev" aria-hidden="true">{usageOpen ? "▾" : "▸"}</span>
        </button>
        {usageOpen ? (
          <div className="tl-turn-end__usage-body" data-testid="session-turn-usage-body">
            {rows.map(([label, value]) => (
              <div key={label} className="tl-turn-end__usage-row">
                <span>{label}</span>
                <span>{value}</span>
              </div>
            ))}
          </div>
        ) : null}
      </div>
    );
  }
  return (
    <div
      className={`tl-turn-end${modifier}`}
      data-testid="session-turn-end"
      data-turn-outcome={turnEnd.outcome ?? "completed"}
      data-turn-tone={formatted.tone}
    >
      <span className="tl-turn-end__icon" aria-hidden="true">
        {formatted.tone === "pending" ? (
          <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.5">
            <circle cx="6" cy="6" r="3" />
          </svg>
        ) : (
          <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round">
            {formatted.tone === "error" || formatted.tone === "stopped" ? (
              <path d="M3 3l6 6M9 3l-6 6" />
            ) : (
              <path d="M2.5 6.3 5 8.8l4.5-5.6" />
            )}
          </svg>
        )}
      </span>
      <span className="tl-turn-end__text">
        {text}
      </span>
    </div>
  );
}

export interface GoalEndSummary {
  durationSeconds?: number | null;
  turns?: number | null;
}

/**
 * Divider shown below an assistant reply that closed an active `/goal`
 * (`<!-- GOAL_COMPLETE -->` or `<!-- GOAL_CANCELLED -->`).
 */
export function GoalEndRow({
  goalEnd,
  summary,
}: {
  goalEnd: "complete" | "cancelled" | null | undefined;
  summary?: GoalEndSummary | null;
}) {
  if (!goalEnd) return null;
  const duration =
    typeof summary?.durationSeconds === "number" && summary.durationSeconds > 0
      ? formatGoalDuration(summary.durationSeconds)
      : null;
  const turns =
    typeof summary?.turns === "number" && summary.turns > 0
      ? `${summary.turns} ${summary.turns === 1 ? "turn" : "turns"}`
      : null;

  let text: string;
  if (goalEnd === "complete") {
    if (duration && turns) {
      text = `Goal complete · ran ${duration} over ${turns}`;
    } else if (duration) {
      text = `Goal complete · ran ${duration}`;
    } else if (turns) {
      text = `Goal complete · ${turns}`;
    } else {
      text = "Goal complete";
    }
  } else if (duration) {
    text = `Goal cancelled after ${duration}`;
  } else {
    text = "Goal cancelled";
  }

  return (
    <div
      className={`tl-goal-end tl-goal-end--${goalEnd}`}
      data-testid="session-goal-end"
      data-goal-end={goalEnd}
    >
      <span className="tl-goal-end__rule" aria-hidden="true" />
      <span className="tl-goal-end__glyph" aria-hidden="true">
        {goalEnd === "complete" ? "◉" : "◌"}
      </span>
      <span className="tl-goal-end__text">{text}</span>
      <span className="tl-goal-end__rule" aria-hidden="true" />
    </div>
  );
}
