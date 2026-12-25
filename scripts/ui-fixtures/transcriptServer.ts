import { createHash } from "node:crypto";
import type { AgentSessionProjectionItem } from "../../web/src/shared/api/agents";
import type { TranscriptAnswer, TranscriptAnswerRow, TranscriptAsk } from "../../web/src/shared/transcript/window";

/** What a scripted server holds of one session's transcript. */
export interface ScriptedTranscript {
  session_id: string;
  /** Every row, in the order the server serves them. */
  items: readonly AgentSessionProjectionItem[];
  transcript_revision?: number;
  /** The most rows an ask with no window opens with, when a check wants a short window. */
  opening?: number;
}

const cursorOf = (item: AgentSessionProjectionItem) => item.event?.cursor ?? null;

/** A cursor names a place, whatever render generation (`c2-`) it was minted in. */
const place = (cursor: string | null) => cursor?.replace(/^c\d+-/, "") ?? null;

/**
 * Answers `POST /sessions/{id}/transcript` as the Runtime Host does
 * (runtime-host/crates/longhouse-runtime/src/routes_workspace/transcript.rs),
 * for the browser checks that play a scripted server against the real page.
 */
export function answerTranscript(
  { session_id, items, transcript_revision = 1, opening = Infinity }: ScriptedTranscript,
  ask: TranscriptAsk,
): TranscriptAnswer & { tool_presentations: Record<string, unknown> } {
  const held = (ask.have ?? "").match(/.{8}/g) ?? [];
  let from = Math.max(0, items.length - Math.min(ask.limit ?? 200, opening));
  if (ask.start) {
    const at = items.findIndex((item) => cursorOf(item) !== null && place(cursorOf(item)) === place(ask.start!));
    // The row it named is no longer served: the window keeps its length.
    const start = at >= 0 ? at : Math.max(0, items.length - held.length);
    from = ask.limit ? Math.max(start, items.length - ask.limit) : start;
  }
  from = Math.max(0, from - (ask.extend ?? 0));
  if (ask.reach) {
    const at = items.findIndex((item) => String(item.event?.id) === ask.reach);
    if (at >= 0) from = Math.min(from, at);
  }
  const tool_presentations: Record<string, unknown> = {};
  const rows: TranscriptAnswerRow[] = [];
  for (const full of items.slice(from)) {
    const hash = createHash("sha256").update(JSON.stringify(full)).digest().subarray(0, 6).toString("base64url");
    const at = held.indexOf(hash);
    const last = rows.at(-1);
    if (at < 0) rows.push({ hash, item: lite(full, tool_presentations) });
    else if (last && "keep" in last && last.keep[0] + last.keep[1] === at) last.keep[1] += 1;
    else rows.push({ keep: [at, 1] });
  }
  return {
    session_id,
    rows,
    tool_presentations,
    start: items.slice(from).map(cursorOf).find(Boolean) ?? null,
    has_older: from > 0,
    total: items.length,
    abandoned_events: 0,
    transcript_revision,
  };
}

/** A row as it is sent: its tool presentation apart, named by reference. */
function lite(item: AgentSessionProjectionItem, presentations: Record<string, unknown>): AgentSessionProjectionItem {
  const presentation = item.event?.tool_presentation;
  if (!item.event || !presentation) return item;
  const { tool_input_json, shell_summary, children, ...shared } = presentation;
  const ref = `p${item.event.id}`;
  presentations[ref] = shared;
  const { tool_presentation: _full, ...event } = item.event;
  return {
    ...item,
    event: {
      ...event,
      tool_presentation_ref: ref,
      tool_presentation_input: { value: tool_input_json ?? null },
      tool_presentation_shell_summary: shell_summary,
      tool_presentation_children: children,
    } as unknown as typeof item.event,
  };
}
