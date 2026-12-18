import type { AgentEvent, AgentEventCompaction } from "@/shared/api/agents";
import { formatCompactTokens, formatTurnDuration } from "./formatters";

/**
 * One compaction as every client shows it: a divider titled by what happened,
 * a line of what the provider reported, and the summary the agent resumed
 * from when the provider wrote one.
 *
 * The server serves each compaction record with the provider's own key for
 * the compaction; the timeline folds the records that share a key into one
 * item. Nothing here reads a label or guesses from text.
 *
 * One compaction is one row. Detail shows only numbers the provider wrote; a
 * number computed from several provider fields (`derived`) carries a tooltip
 * saying so. The summary sits behind a toggle when the provider wrote it
 * readably; Codex's is encrypted. There is no compaction state in the header.
 */
export interface CompactionDescription {
  title: string;
  detail: string | null;
  /** Which numbers in `detail` were computed from several provider counts, for a tooltip. */
  derivedNote: string | null;
  /** Old tool output cleared (Claude microcompact); the conversation itself was kept. */
  micro: boolean;
  /** The text the agent continued from, when the provider recorded it readably. */
  summary: string | null;
}

type CompactionEvent = Pick<AgentEvent, "content_text" | "compaction">;

const COUNT_LABELS: Record<string, string> = {
  pre_tokens: "tokens before",
  post_tokens: "tokens after",
  summary_tokens: "summary tokens",
  tokens_saved: "tokens saved",
  duration_ms: "duration",
};

/** The compaction a record belongs to, with a marker's `covers` resolved. */
export function compactionKey(event: CompactionEvent, aliases: ReadonlyMap<string, string>): string | null {
  const key = event.compaction?.key;
  if (!key) return null;
  return aliases.get(key) ?? key;
}

/** Keys a marker says name the same compaction (Claude summaries parsed in a later chunk). */
export function compactionAliases(events: Iterable<CompactionEvent>): Map<string, string> {
  const aliases = new Map<string, string>();
  for (const event of events) {
    const compaction = event.compaction;
    if (!compaction?.covers) continue;
    for (const covered of compaction.covers) aliases.set(covered, compaction.key);
  }
  return aliases;
}

function capitalize(value: string): string {
  return value.charAt(0).toUpperCase() + value.slice(1);
}

/** The records' facts as one: a count comes from the first record that has it. */
function merged(records: AgentEventCompaction[]): AgentEventCompaction & { derived: string[] } {
  const out: AgentEventCompaction & { derived: string[] } = { ...records[0], derived: [] };
  for (const field of Object.keys(COUNT_LABELS) as (keyof typeof COUNT_LABELS)[]) {
    const source = records.find((record) => record[field as keyof AgentEventCompaction] != null);
    (out as unknown as Record<string, unknown>)[field] = source ? source[field as keyof AgentEventCompaction] : null;
    if (source?.derived?.includes(field)) out.derived.push(field);
  }
  out.trigger = records.find((record) => record.trigger)?.trigger ?? null;
  out.kind = records.some((record) => record.kind === "micro") ? "micro" : "full";
  out.summary = records.find((record) => record.summary === "text")?.summary ?? records.find((record) => record.summary)?.summary ?? null;
  return out;
}

function detailLine(facts: AgentEventCompaction): string | null {
  const parts: string[] = [];
  if (facts.trigger) parts.push(capitalize(facts.trigger));
  const pre = facts.pre_tokens;
  const post = facts.post_tokens;
  if (pre != null && post != null) {
    parts.push(`${formatCompactTokens(pre)} → ${formatCompactTokens(post)} tokens`);
  } else if (pre != null) {
    parts.push(`${formatCompactTokens(pre)} tokens`);
  } else if (post != null) {
    parts.push(`${formatCompactTokens(post)} tokens after`);
  }
  if (facts.summary_tokens != null) parts.push(`${formatCompactTokens(facts.summary_tokens)}-token summary`);
  if (facts.tokens_saved != null) parts.push(`${formatCompactTokens(facts.tokens_saved)} saved`);
  if (facts.duration_ms != null && facts.duration_ms > 0) parts.push(formatTurnDuration(facts.duration_ms));
  if (facts.summary === "encrypted") parts.push("summary encrypted by the provider");
  return parts.length > 0 ? parts.join(" · ") : null;
}

export function describeCompaction(event: CompactionEvent, parts?: readonly CompactionEvent[] | null): CompactionDescription {
  const rows = [event, ...(parts ?? [])];
  const records = rows.map((row) => row.compaction).filter((record): record is AgentEventCompaction => record != null);
  if (records.length === 0) {
    return { title: "Context compacted", detail: null, derivedNote: null, micro: false, summary: null };
  }
  const facts = merged(records);
  const summary =
    rows
      .filter((row) => row.compaction?.summary === "text")
      .map((row) => row.content_text?.trim() ?? "")
      .filter(Boolean)
      .join("\n\n") || null;
  const micro = facts.kind === "micro";
  return {
    title: micro ? "Context microcompacted" : "Context compacted",
    detail: detailLine(facts),
    derivedNote:
      facts.derived.length > 0
        ? `Computed from several provider counts: ${facts.derived.map((field) => COUNT_LABELS[field] ?? field).join(", ")}`
        : null,
    micro,
    summary,
  };
}
