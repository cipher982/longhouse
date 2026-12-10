import type { AgentEvent, AgentEventCompaction } from "@/shared/api/agents";
import { formatCompactTokens, formatTurnDuration } from "./formatters";
import { summarizeCompactionNotice } from "./providerNotice";

/**
 * One compaction as every client shows it: a divider titled by what happened,
 * a line of what the provider reported (trigger, tokens before and after,
 * duration), and the summary the agent resumed from when the provider wrote one.
 *
 * Providers record a compaction as a marker, a summary, or both (Claude writes
 * a boundary and then a summary row); the server classifies each as a
 * `compaction_boundary` row and the timeline folds an adjacent pair into one
 * item. Spec: control-plane/docs/specs/context-compaction.md.
 */
export interface CompactionDescription {
  title: string;
  detail: string | null;
  /** Old tool output cleared (Claude microcompact); the conversation itself was kept. */
  micro: boolean;
  /** The text the agent continued from, when the provider recorded it. */
  summary: string | null;
}

/** A boundary marker's own text: a stock label, optionally with legacy `[key=value]` hints. */
const STOCK_LABEL = /^(?:conversation compacted|context compacted|context microcompacted|microcompacted[^\n[]*)\s*(?:\[[^\]\n]*\])?$/i;
/** Shorter single-line text is a one-line note (Claude's `summary` title row), not a resumable summary. */
const SUMMARY_MIN_CHARS = 200;

/** True when the row's text is the summary the agent resumed from rather than a label. */
export function isCompactionSummaryText(text: string | null | undefined): boolean {
  const trimmed = (text ?? "").trim();
  if (!trimmed || STOCK_LABEL.test(trimmed)) return false;
  return trimmed.includes("\n") || trimmed.length >= SUMMARY_MIN_CHARS;
}

function capitalize(value: string): string {
  return value.charAt(0).toUpperCase() + value.slice(1);
}

function structuredDetail(facts: AgentEventCompaction): string | null {
  const parts: string[] = [];
  if (facts.trigger) parts.push(capitalize(facts.trigger));
  const pre = facts.pre_tokens;
  const post = facts.post_tokens;
  if (pre != null && post != null) {
    parts.push(`${formatCompactTokens(pre)} → ${formatCompactTokens(post)} tokens`);
  } else if (pre != null) {
    parts.push(`${formatCompactTokens(pre)} tokens`);
  }
  if (facts.tokens_saved != null) parts.push(`${formatCompactTokens(facts.tokens_saved)} saved`);
  if (facts.duration_ms != null && facts.duration_ms > 0) parts.push(formatTurnDuration(facts.duration_ms));
  return parts.length > 0 ? parts.join(" · ") : null;
}

export function describeCompaction(
  event: Pick<AgentEvent, "content_text" | "compaction">,
  summaryEvent?: Pick<AgentEvent, "content_text" | "compaction"> | null,
): CompactionDescription {
  const ownText = event.content_text ?? "";
  const ownIsSummary = isCompactionSummaryText(ownText);
  const summarySource = ownIsSummary ? ownText : summaryEvent?.content_text;
  const summary = isCompactionSummaryText(summarySource) ? (summarySource ?? "").trim() : null;
  // Rows stored before the fact was served carry their numbers in the label.
  const legacy = ownIsSummary ? null : summarizeCompactionNotice(ownText);
  // The fact sits on whichever row the provider wrote it at: Claude's marker,
  // OpenCode's summary.
  const facts = event.compaction ?? summaryEvent?.compaction ?? null;
  const micro = facts?.micro ?? legacy?.title === "Context microcompacted";
  const detail = (facts ? structuredDetail(facts) : null) ?? legacy?.detail ?? null;
  return {
    title: micro ? "Context microcompacted" : "Context compacted",
    detail,
    micro,
    summary,
  };
}
