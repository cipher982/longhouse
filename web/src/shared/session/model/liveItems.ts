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
import { isLivePreviewEvent, transcriptPreviewKind } from "./timelineModel";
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


const squash = (text: string) => text.replace(/\s+/g, " ").trim();
const at = (stamp: string | null | undefined) => Date.parse(stamp ?? "") || 0;

function sameReply(a: Preview, b: Preview): boolean {
  if (a.timestamp && a.timestamp === b.timestamp) return true;
  const [x, y] = [squash(a.text), squash(b.text)];
  return x.startsWith(y) || y.startsWith(x);
}

/** Longer than this, a thought may reach the stream's live-text cap and lose its start. */
const LONG_THOUGHT = 1_000;
/** A frame this long that an older held thought starts with is a replay of it, not a new block. */
const SAME_WORDS = 40;

/**
 * More of the same thought: its text grew, or the kept tail of a long one
 * moved on. A shorter text is a new block (the engine starts one at each
 * `thinking_start`), even when it opens with the same words.
 */
function sameThought(held: Preview, next: Preview): boolean {
  const [x, y] = [squash(held.text), squash(next.text)];
  if (!x || !y || y.length < x.length) return false;
  // Past the live-text cap the stream keeps the thought's tail, so its start moves on.
  return y.startsWith(x) || (x.length >= LONG_THOUGHT && y.includes(x.slice(-200)));
}


const isCall = (preview: Preview) => {
  const kind = transcriptPreviewKind(preview);
  return kind === "tool" || kind === "subagent";
};

const FINAL = new Set(["completed", "failed", "dropped"]);

/** What a call's start says and its end may not: OMP's `tool_execution_end` carries no arguments. */
const CALL_FIELDS = ["tool_name", "tool_input_json", "tool_intent", "tool_intent_source", "tool_target"] as const;

/**
 * `held`, updated in place: the item keeps the identity and time it was first
 * seen, and what an earlier frame said that this one leaves out.
 */
function grow(held: readonly Preview[], index: number, preview: Preview): readonly Preview[] {
  const was = held[index];
  // A finished call never runs again: a frame saying so is older than the one held.
  if (isCall(was) && FINAL.has(was.tool_call_state ?? "") && !FINAL.has(preview.tool_call_state ?? "")) return held;
  if (
    was.text === preview.text &&
    was.tool_call_state === preview.tool_call_state &&
    was.tool_output_text === preview.tool_output_text
  ) {
    return held;
  }
  const kept = Object.fromEntries(
    [...CALL_FIELDS, "tool_output_text" as const].flatMap((field) => (preview[field] == null && was[field] != null ? [[field, was[field]]] : [])),
  );
  const next: Preview = { ...preview, ...kept, event_id: was.event_id, timestamp: was.timestamp };
  return held.map((item, i) => (i === index ? next : item));
}

/** `held` with this live frame in it. Same array back when nothing changed. */
export function holdLive(held: readonly Preview[], preview: Preview | null | undefined): readonly Preview[] {
  if (!preview || preview.is_stale || !preview.timestamp) return held;
  const kind = transcriptPreviewKind(preview);
  if (kind === "reply") {
    if (!squash(preview.text)) return held;
    const index = held.findIndex((item) => transcriptPreviewKind(item) === "reply" && sameReply(item, preview));
    return index < 0 ? [...held, preview] : grow(held, index, preview);
  }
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

const isReasoning = (event: AgentEvent) => event.item?.kind === "reasoning" || event.interaction_kind === "provider_reasoning";

/**
 * The agent said or thought something newer than `stamp` and it is saved: a
 * live item older than that was saved too, or never will be. Calls and their
 * results do not count (a parallel call can finish while another runs), nor
 * does a user row (a steer lands while the work runs).
 */
function caughtUp(stamp: number, items: readonly AgentSessionProjectionItem[]): boolean {
  return items.some(({ event }) => {
    if (!event || isLivePreviewEvent(event) || event.tool_name) return false;
    if (!(event.role === "assistant" || isReasoning(event))) return false;
    return at(event.timestamp) > stamp;
  });
}

/** A provisional call start OMP saves mid-turn says less than the live call; it gives way to it instead. */
const isToolStart = (event: AgentEvent) => event.item?.kind === "tool_start";

function drawn(item: Preview, items: readonly AgentSessionProjectionItem[]): boolean {
  const kind = transcriptPreviewKind(item);
  const stamp = at(item.timestamp);
  if (kind === "reply") {
    const text = squash(item.text);
    return items.some(({ event }) => {
      if (!event || isLivePreviewEvent(event)) return false;
      const saved = squash(event.content_text ?? "");
      if (!saved || (event.role !== "assistant" && event.role !== "user")) return false;
      if (isReasoning(event)) return false;
      if (event.role === "assistant" && (saved.startsWith(text) || text.startsWith(saved)) && saved.length > 1) return true;
      // The conversation moved past it: that reply was never going to be saved.
      return at(event.timestamp) > stamp;
    });
  }
  if (isCall(item)) {
    const id = item.tool_call_id;
    return (
      items.some(({ event }) =>
        Boolean(event && !isLivePreviewEvent(event) && !isToolStart(event) && event.tool_call_id === id && event.tool_name),
      ) ||
      caughtUp(stamp, items)
    );
  }
  // A thought: its saved row in this turn, by its words, or the agent moved past it.
  const opening = squash(item.text).slice(0, 40);
  const turnStart = Math.max(
    0,
    ...items.flatMap(({ event }) => (event?.role === "user" && !isLivePreviewEvent(event) && at(event.timestamp) <= stamp ? [at(event.timestamp)] : [])),
  );
  return (
    caughtUp(stamp, items) ||
    items.some(({ event }) =>
      Boolean(
        event &&
          !isLivePreviewEvent(event) &&
          isReasoning(event) &&
          at(event.timestamp) >= turnStart &&
          squash(event.content_text ?? "").includes(opening),
      ),
    )
  );
}

export function unsavedLive(
  held: readonly Preview[],
  items: readonly AgentSessionProjectionItem[],
): readonly Preview[] {
  return held.some((item) => drawn(item, items)) ? held.filter((item) => !drawn(item, items)) : held;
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
    event_origin: "live_provisional",
    ...over,
  };
}

function liveEvents(item: Preview, runEnded: boolean): AgentEvent[] {
  const kind = transcriptPreviewKind(item);
  if (kind === "reply") {
    // The reply row a page has drawn since replies were held: its id is the preview's, negated.
    return [liveEvent(item, { id: -Math.abs(item.event_id), role: item.role || "assistant", content_text: item.text, event_origin: undefined })];
  }
  if (kind === "thinking") {
    return [
      liveEvent(item, {
        id: `synthetic:live-thought:${item.timestamp}:${item.event_id}`,
        role: "system",
        interaction_kind: "provider_reasoning",
        item: { kind: "reasoning", visibility: "full" } as AgentEvent["item"],
        content_text: item.text,
      }),
    ];
  }
  const id = item.tool_call_id!;
  // A run that ended with a call still running here finished it; its saved row is on the way.
  const state = runEnded && (item.tool_call_state ?? "running") === "running" ? "completed" : (item.tool_call_state ?? "running");
  const call = liveEvent(item, {
    id: `synthetic:live-call:${id}`,
    role: "assistant",
    tool_name: item.tool_name,
    tool_input_json: item.tool_input_json ?? null,
    tool_call_id: id,
    tool_call_state: state,
    tool_intent: item.tool_intent ?? null,
    tool_intent_source: item.tool_intent_source ?? null,
    tool_target: item.tool_target ?? null,
  });
  if (state === "running") return [call];
  return [
    call,
    liveEvent(item, {
      id: `synthetic:live-result:${id}`,
      role: "tool",
      tool_name: item.tool_name,
      tool_call_id: id,
      tool_call_state: state,
      tool_output_text: item.tool_output_text ?? null,
    }),
  ];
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
  const userAt = items.flatMap(({ event }, index) => (event?.role === "user" && !isLivePreviewEvent(event) ? [{ index, stamp: at(event.timestamp) }] : []));
  const before = new Map<number, AgentSessionProjectionItem[]>();
  for (const item of shown) {
    const stamp = at(item.timestamp);
    const index = userAt.find((user) => user.stamp > stamp)?.index ?? items.length;
    const drawn = liveEvents(item, runEnded).map(
      (event): AgentSessionProjectionItem => ({ kind: "event", session_id: sessionId, timestamp: event.timestamp, event }),
    );
    before.set(index, [...(before.get(index) ?? []), ...drawn]);
  }
  return [...items.flatMap((item, index) => [...(before.get(index) ?? []), item]), ...(before.get(items.length) ?? [])];
}
