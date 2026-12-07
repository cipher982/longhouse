/**
 * Live items: what the agent said or did on the live stream that the page has
 * not drawn from the saved transcript yet. Each is drawn as a provisional row
 * and stays until its saved row is drawn, under the same work row.
 *
 * The saved transcript is as fast as the provider writes its file. Claude
 * Code writes each block within a second; OMP over a Cursor model writes the
 * whole turn as one message when the turn ends, and a new OMP session has no
 * file at all until then. The stream already names every call by the
 * provider's own id, so the page shows the work from the stream and lets the
 * saved rows replace it.
 *
 * The server keeps one live preview and drops it when it commits, which is not
 * when this page has the row: a read takes time, and a host can commit a row
 * it does not serve. So the page keeps every item it drew and retires each by
 * what is drawn.
 */
import { parseUTC } from "@/shared/lib/dateUtils";
import { isLivePreviewEvent, transcriptPreviewKind } from "./timelineModel";
import { isReasoningEvent } from "./thoughtProse";
import type { AgentEvent, AgentSession, AgentSessionProjectionItem } from "@/shared/api/agents";

type Preview = NonNullable<AgentSession["transcript_preview"]>;

/**
 * Providers whose live calls carry the same id as their saved call rows, so a
 * live call is replaced by its saved row rather than drawn twice. Pi and OMP
 * name a call once (`toolCallId`) for the stream, the `tool_execution_start`
 * record and the saved message. Others keep calls and thoughts in the dock
 * until their ids are checked.
 */
export const LIVE_ROW_PROVIDERS: ReadonlySet<string> = new Set(["omp", "pi"]);

const squash = (text: string | null | undefined) => (text ?? "").replace(/\s+/g, " ").trim();
const at = (stamp: string | null | undefined) => (stamp ? parseUTC(stamp).getTime() || 0 : 0);

/** Longer than this, a thought may reach the stream's live-text cap and lose its start. */
const LONG_THOUGHT = 1_000;
/** A frame this long that an older held thought starts with is a replay of it, not a new block. */
const SAME_WORDS = 40;
/** A call in one of these states never runs again. */
const FINAL = new Set(["completed", "failed", "dropped"]);
/** What an earlier frame of a call says and a later one may leave out: OMP's `tool_execution_end` carries no arguments. */
const KEPT_FIELDS = ["tool_name", "tool_input_json", "tool_intent", "tool_intent_source", "tool_target", "tool_output_text"] as const;

const isCall = (preview: Preview) => {
  const kind = transcriptPreviewKind(preview);
  return kind === "tool" || kind === "subagent";
};

function sameReply(a: Preview, b: Preview): boolean {
  if (a.timestamp && a.timestamp === b.timestamp) return true;
  const [x, y] = [squash(a.text), squash(b.text)];
  return x.startsWith(y) || y.startsWith(x);
}

/**
 * More of the same thought: its text grew from the same start, or, past the
 * live-text cap where the stream keeps only the tail, its tail moved on. A
 * shorter text is a new block (the engine starts one at each `thinking_start`).
 */
function sameThought(held: Preview, next: Preview): boolean {
  const [x, y] = [squash(held.text), squash(next.text)];
  if (!x || !y || y.length < x.length) return false;
  return y.startsWith(x) || (x.length >= LONG_THOUGHT && y.includes(x.slice(-200)));
}

/**
 * `held`, updated in place: the item keeps the identity and time it was first
 * seen, and what an earlier frame said that this one leaves out. A finished
 * call never runs again: a frame saying so is older than the one held.
 */
function grow(held: readonly Preview[], index: number, preview: Preview): readonly Preview[] {
  const was = held[index];
  if (isCall(was) && FINAL.has(was.tool_call_state ?? "") && !FINAL.has(preview.tool_call_state ?? "")) return held;
  if (was.text === preview.text && was.tool_call_state === preview.tool_call_state && was.tool_output_text === preview.tool_output_text) {
    return held;
  }
  const kept = Object.fromEntries(KEPT_FIELDS.flatMap((field) => (preview[field] == null && was[field] != null ? [[field, was[field]]] : [])));
  const next: Preview = { ...preview, ...kept, event_id: was.event_id, timestamp: was.timestamp };
  return held.map((item, i) => (i === index ? next : item));
}

/**
 * `held` with this live frame in it. Same array back when nothing changed.
 * Without `rows`, only replies are held: calls and thoughts stay in the dock.
 */
export function holdLive(
  held: readonly Preview[],
  preview: Preview | null | undefined,
  { rows = true }: { rows?: boolean } = {},
): readonly Preview[] {
  if (!preview || preview.is_stale || !preview.timestamp) return held;
  const kind = transcriptPreviewKind(preview);
  if (kind === "reply") {
    if (!squash(preview.text)) return held;
    const index = held.findIndex((item) => transcriptPreviewKind(item) === "reply" && sameReply(item, preview));
    if (index < 0) return [...held, preview];
    // Reply text only grows: a shorter start of the held text is an older frame
    // (a read that started before the newest frame and landed after it).
    const [was, now] = [squash(held[index].text), squash(preview.text)];
    return now.length < was.length && was.startsWith(now) ? held : grow(held, index, preview);
  }
  if (!rows) return held;
  if (isCall(preview)) {
    const id = preview.tool_call_id;
    if (!id || !preview.tool_name) return held;
    const index = held.findIndex((item) => isCall(item) && item.tool_call_id === id);
    return index < 0 ? [...held, preview] : grow(held, index, preview);
  }
  if (kind === "thinking") {
    const text = squash(preview.text);
    if (!text) return held;
    // A frame again (a reconnect, a replayed batch): the thought it belongs to is held already.
    const replay = (item: Preview) =>
      transcriptPreviewKind(item) === "thinking" && (squash(item.text) === text || (text.length >= SAME_WORDS && squash(item.text).startsWith(text)));
    if (held.some(replay)) return held;
    // Only the newest item grows: a thought after a call is the next block.
    const index = held.length - 1;
    return index >= 0 && transcriptPreviewKind(held[index]) === "thinking" && sameThought(held[index], preview)
      ? grow(held, index, preview)
      : [...held, preview];
  }
  return held;
}

/** What the saved rows say, read once per pass: every held item is checked against it. */
interface Saved {
  /** Calls saved in full. A provisional start OMP saves mid-turn says less than the live call, so it is not one. */
  callIds: Set<string>;
  /** The newest thing the agent said or thought. Calls and results do not count: a parallel call can finish while another runs. */
  newestAgentAt: number;
  /** User rows' times, oldest first. A steer lands while the work runs, so it never retires live work. */
  userAts: number[];
  replies: Array<{ at: number; text: string; role: string }>;
  thoughts: Array<{ at: number; text: string }>;
}

function readSaved(items: readonly AgentSessionProjectionItem[]): Saved {
  const saved: Saved = { callIds: new Set(), newestAgentAt: 0, userAts: [], replies: [], thoughts: [] };
  for (const { event } of items) {
    if (!event || isLivePreviewEvent(event)) continue;
    const stamp = at(event.timestamp);
    if (event.tool_name) {
      if (event.tool_call_id && event.item?.kind !== "tool_start") saved.callIds.add(event.tool_call_id);
      continue;
    }
    if (isReasoningEvent(event)) {
      saved.newestAgentAt = Math.max(saved.newestAgentAt, stamp);
      saved.thoughts.push({ at: stamp, text: squash(event.content_text) });
      continue;
    }
    if (event.role === "assistant") saved.newestAgentAt = Math.max(saved.newestAgentAt, stamp);
    if (event.role === "user") saved.userAts.push(stamp);
    if ((event.role === "assistant" || event.role === "user") && event.content_text) {
      saved.replies.push({ at: stamp, text: squash(event.content_text), role: event.role });
    }
  }
  saved.userAts.sort((x, y) => x - y);
  return saved;
}

function drawn(item: Preview, saved: Saved): boolean {
  const kind = transcriptPreviewKind(item);
  const stamp = at(item.timestamp);
  if (kind === "reply") {
    const text = squash(item.text);
    return saved.replies.some(
      (reply) =>
        // The conversation moved past it: that reply was never going to be saved.
        reply.at > stamp ||
        (reply.role === "assistant" && reply.text.length > 1 && (reply.text.startsWith(text) || text.startsWith(reply.text))),
    );
  }
  if (saved.newestAgentAt > stamp) return true;
  if (isCall(item)) return saved.callIds.has(item.tool_call_id ?? "");
  // A thought: its saved row in this turn, by its words, whatever the saved row's time.
  const opening = squash(item.text).slice(0, 40);
  const turnStart = saved.userAts.filter((userAt) => userAt <= stamp).at(-1) ?? 0;
  return saved.thoughts.some((thought) => thought.at >= turnStart && thought.text.includes(opening));
}

export function unsavedLive(held: readonly Preview[], items: readonly AgentSessionProjectionItem[]): readonly Preview[] {
  if (held.length === 0) return held;
  const saved = readSaved(items);
  const next = held.filter((item) => !drawn(item, saved));
  return next.length === held.length ? held : next;
}

function liveEvent(item: Preview, over: Partial<AgentEvent> & Pick<AgentEvent, "id" | "role">): AgentEvent {
  return {
    content_text: null,
    tool_name: null,
    tool_input_json: null,
    tool_output_text: null,
    tool_call_id: null,
    tool_call_state: null,
    timestamp: item.timestamp!,
    in_active_context: true,
    is_head_branch: true,
    ...over,
  };
}

function liveEvents(item: Preview, runEnded: boolean): AgentEvent[] {
  const kind = transcriptPreviewKind(item);
  if (kind === "reply") {
    // The reply row a page has drawn since replies were held: its id is the preview's, negated.
    return [liveEvent(item, { id: -Math.abs(item.event_id), role: item.role || "assistant", content_text: item.text })];
  }
  if (kind === "thinking") {
    return [
      liveEvent(item, {
        id: `synthetic:live-thought:${item.timestamp}:${item.event_id}`,
        role: "system",
        event_origin: "live_provisional",
        interaction_kind: "provider_reasoning",
        item: { kind: "reasoning", visibility: "full" } as AgentEvent["item"],
        content_text: item.text,
      }),
    ];
  }
  const id = item.tool_call_id!;
  // A run that ended with a call still running here finished it; its saved row is on the way.
  const held = item.tool_call_state ?? "running";
  const state = runEnded && held === "running" ? "completed" : held;
  const call = liveEvent(item, {
    id: `synthetic:live-call:${id}`,
    role: "assistant",
    event_origin: "live_provisional",
    tool_name: item.tool_name,
    tool_input_json: item.tool_input_json ?? null,
    tool_call_id: id,
    tool_call_state: state,
    tool_intent: item.tool_intent ?? null,
    tool_intent_source: item.tool_intent_source ?? null,
    tool_target: item.tool_target ?? null,
  });
  if (state === "running") return [call];
  const result = liveEvent(item, {
    id: `synthetic:live-result:${id}`,
    role: "tool",
    event_origin: "live_provisional",
    tool_name: item.tool_name,
    tool_call_id: id,
    tool_call_state: state,
    tool_output_text: item.tool_output_text ?? null,
  });
  return [call, result];
}

/**
 * The saved rows with every live item not saved yet, in the order the stream
 * sent them, each before the first saved user row newer than it: a steer that
 * lands while the work runs reads after the work it came after. Calls and
 * thoughts only with `rows`; replies always.
 */
export function withLive(
  items: AgentSessionProjectionItem[],
  held: readonly Preview[],
  sessionId: string,
  { rows, runEnded = false }: { rows: boolean; runEnded?: boolean },
): AgentSessionProjectionItem[] {
  const shown = rows ? held : held.filter((item) => transcriptPreviewKind(item) === "reply");
  if (shown.length === 0) return items;
  const users: Array<{ index: number; at: number }> = [];
  items.forEach(({ event }, index) => {
    if (event?.role === "user" && !isLivePreviewEvent(event)) users.push({ index, at: at(event.timestamp) });
  });
  const before = new Map<number, AgentSessionProjectionItem[]>();
  for (const item of shown) {
    const stamp = at(item.timestamp);
    const index = users.find((user) => user.at > stamp)?.index ?? items.length;
    let slot = before.get(index);
    if (!slot) before.set(index, (slot = []));
    for (const event of liveEvents(item, runEnded)) slot.push({ kind: "event", session_id: sessionId, timestamp: event.timestamp, event });
  }
  const out: AgentSessionProjectionItem[] = [];
  items.forEach((item, index) => {
    const slot = before.get(index);
    if (slot) out.push(...slot);
    out.push(item);
  });
  out.push(...(before.get(items.length) ?? []));
  return out;
}
