/**
 * A reply the reader has seen stays until its saved row is drawn. The server
 * keeps one live preview and drops it when it commits, which is not when this
 * page has the row: a read takes time, and a host can commit a row it does not
 * serve. The page keeps every reply it drew and retires each by what is drawn.
 */
import { transcriptPreviewKind } from "./timelineModel";
import type { AgentSession, AgentSessionProjectionItem } from "@/shared/api/agents";

type Preview = NonNullable<AgentSession["transcript_preview"]>;

const squash = (text: string) => text.replace(/\s+/g, " ").trim();

function sameReply(a: Preview, b: Preview): boolean {
  if (a.timestamp && a.timestamp === b.timestamp) return true;
  const [x, y] = [squash(a.text), squash(b.text)];
  return x.startsWith(y) || y.startsWith(x);
}

/** `held` with this preview in it. Same array back when nothing changed. */
export function holdReply(held: readonly Preview[], preview: Preview | null | undefined): readonly Preview[] {
  if (!preview || preview.is_stale || transcriptPreviewKind(preview) !== "reply") return held;
  if (!preview.timestamp || !squash(preview.text)) return held;
  const at = held.findIndex((reply) => sameReply(reply, preview));
  if (at < 0) return [...held, preview];
  if (held[at].text === preview.text) return held;
  // The row keeps its identity while its text grows.
  return held.map((reply, index) =>
    index === at ? { ...preview, event_id: reply.event_id, timestamp: reply.timestamp } : reply,
  );
}

function drawn(reply: Preview, items: readonly AgentSessionProjectionItem[]): boolean {
  const text = squash(reply.text);
  const at = Date.parse(reply.timestamp ?? "");
  return items.some(({ event }) => {
    if (!event) return false;
    const saved = squash(event.content_text ?? "");
    if (!saved || (event.role !== "assistant" && event.role !== "user")) return false;
    if (event.item?.kind === "reasoning" || event.interaction_kind === "provider_reasoning") return false;
    if (event.role === "assistant" && (saved.startsWith(text) || text.startsWith(saved)) && saved.length > 1) return true;
    // The conversation moved past it: that reply was never going to be saved.
    return Date.parse(event.timestamp) > at;
  });
}

export function unsavedReplies(
  held: readonly Preview[],
  items: readonly AgentSessionProjectionItem[],
): readonly Preview[] {
  return held.some((reply) => drawn(reply, items)) ? held.filter((reply) => !drawn(reply, items)) : held;
}

export function withHeldReplies(
  items: AgentSessionProjectionItem[],
  replies: readonly Preview[],
  sessionId: string,
): AgentSessionProjectionItem[] {
  if (replies.length === 0) return items;
  return [
    ...items,
    ...replies.map(
      (reply): AgentSessionProjectionItem => ({
        kind: "event",
        session_id: sessionId,
        timestamp: reply.timestamp!,
        event: {
          id: -Math.abs(reply.event_id),
          role: reply.role || "assistant",
          content_text: reply.text,
          tool_name: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          tool_call_state: null,
          timestamp: reply.timestamp!,
          in_active_context: true,
          is_head_branch: true,
        },
      }),
    ),
  ];
}
