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
import { isReasoningEvent, stripLegacyReasoningPrefix } from "./thoughtProse";
import type { AgentEvent, AgentSession, AgentSessionProjectionItem } from "@/shared/api/agents";

type Preview = NonNullable<AgentSession["transcript_preview"]>;

/**
 * Providers whose live calls carry the same id as their saved call rows, so a
 * live call is replaced by its saved row rather than drawn twice. Pi and OMP
 * name a call once (`toolCallId`) for the stream, the `tool_execution_start`
 * record and the saved message. Thoughts are retired by text and turn, so all
 * providers draw live thoughts in the transcript (`WorkWindow`); only live
 * calls wait for matching ids.
 */
export const LIVE_ROW_PROVIDERS: ReadonlySet<string> = new Set(["omp", "pi"]);

/**
 * Providers that stamp a saved reply with the time it started: OpenCode a
 * part, Antigravity a step (measured on david010, 2026-12-11: Antigravity's
 * saved reply is 5 to 23 s older than the stream's last frame). Every other
 * provider stamps a row when it writes it, after the reply's last word
 * (Claude, Pi and OMP within 0.15 s of the last frame), so a live reply sorts
 * below every row saved while it streams.
 */
export const SAVED_AT_START_PROVIDERS: ReadonlySet<string> = new Set(["opencode", "antigravity"]);

const squash = (text: string | null | undefined) => (text ?? "").replace(/\s+/g, " ").trim();
/** Text with no whitespace at all: the stream and the saved row may break lines differently (Codex joins parts with none live, with newlines saved). */
const bare = (text: string | null | undefined) => (text ?? "").replace(/\s+/g, "");
const at = (stamp: string | null | undefined) => (stamp ? parseUTC(stamp).getTime() || 0 : 0);

/** Longer than this, a thought may reach the stream's live-text cap and lose its start. */
const LONG_THOUGHT = 1_000;
/** A frame this long that an older held thought starts with is a replay of it, not a new block. */
const SAME_WORDS = 40;
/** A call in one of these states never runs again. */
const FINAL = new Set(["completed", "failed", "dropped"]);
/**
 * Page-only copy of a held preview. `timestamp` stays the first frame's time
 * (row keys and `sameReply` depend on it); `completed_at` records the first
 * frame that marked a reply complete so it can sit ahead of later user rows.
 */
type HeldPreview = Preview & { completed_at?: string };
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
function grow(held: readonly HeldPreview[], index: number, preview: Preview): readonly HeldPreview[] {
  const was = held[index];
  if (isCall(was) && FINAL.has(was.tool_call_state ?? "") && !FINAL.has(preview.tool_call_state ?? "")) return held;
  const isReply = transcriptPreviewKind(was) === "reply";
  const isComplete = preview.is_complete === true || was.is_complete === true;
  const completedAt = isReply
    ? (was.completed_at ?? (preview.is_complete === true ? (preview.timestamp ?? undefined) : undefined))
    : undefined;
  if (
    was.text === preview.text &&
    was.tool_call_state === preview.tool_call_state &&
    was.tool_output_text === preview.tool_output_text &&
    was.is_complete === isComplete &&
    was.completed_at === completedAt
  ) {
    return held;
  }
  const kept = Object.fromEntries(KEPT_FIELDS.flatMap((field) => (preview[field] == null && was[field] != null ? [[field, was[field]]] : [])));
  const next: HeldPreview = {
    ...preview,
    ...kept,
    event_id: was.event_id,
    timestamp: was.timestamp,
    is_complete: isComplete,
    ...(completedAt ? { completed_at: completedAt } : {}),
  };
  return held.map((item, i) => (i === index ? next : item));
}

/**
 * `held` with this live frame in it. Same array back when nothing changed.
 * Replies are always held; `thoughts` holds live thinking for the transcript's
 * work window, and `rows` holds live tool/subagent calls.
 */
export function holdLive(
  held: readonly HeldPreview[],
  preview: Preview | null | undefined,
  { rows = true, thoughts = rows }: { rows?: boolean; thoughts?: boolean } = {},
): readonly HeldPreview[] {
  if (!preview || preview.is_stale || !preview.timestamp) return held;
  const kind = transcriptPreviewKind(preview);
  if (kind === "reply") {
    if (!squash(preview.text)) return held;
    const index = held.findIndex((item) => transcriptPreviewKind(item) === "reply" && sameReply(item, preview));
    if (index < 0) {
      return [...held, preview.is_complete === true ? { ...preview, completed_at: preview.timestamp } : preview];
    }
    // Reply text only grows: a shorter start of the held text is an older frame
    // (a read that started before the newest frame and landed after it).
    const [was, now] = [squash(held[index].text), squash(preview.text)];
    return now.length < was.length && was.startsWith(now) ? held : grow(held, index, preview);
  }
  if (kind === "thinking") {
    if (!thoughts) return held;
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
  if (!rows) return held;
  if (isCall(preview)) {
    const id = preview.tool_call_id;
    if (!id || !preview.tool_name) return held;
    const index = held.findIndex((item) => isCall(item) && item.tool_call_id === id);
    return index < 0 ? [...held, preview] : grow(held, index, preview);
  }
  return held;
}

/** What the saved rows say, read once per pass: every held item is checked against it. */
interface Saved {
  /** Calls saved in full. A provisional start OMP saves mid-turn says less than the live call, so it is not one. */
  callIds: Set<string>;
  /** The newest thing the agent said or thought. Calls and results do not count: a parallel call can finish while another runs. */
  newestAgentAt: number;
  /** The newest row the agent wrote, calls included: after a user row, the agent answered it. */
  newestAgentRowAt: number;
  /** User rows' times, oldest first. A steer lands while the work runs, so it never retires live work. */
  userAts: number[];
  /** Saved replies: their time and their words with no whitespace. */
  replies: Array<{ at: number; text: string }>;
  thoughts: Array<{ at: number; text: string }>;
}

function readSaved(items: readonly AgentSessionProjectionItem[]): Saved {
  const saved: Saved = { callIds: new Set(), newestAgentAt: 0, newestAgentRowAt: 0, userAts: [], replies: [], thoughts: [] };
  for (const { event } of items) {
    if (!event || isLivePreviewEvent(event)) continue;
    const stamp = at(event.timestamp);
    if (event.role === "user") {
      saved.userAts.push(stamp);
      continue;
    }
    if (event.role === "assistant" || isReasoningEvent(event)) saved.newestAgentRowAt = Math.max(saved.newestAgentRowAt, stamp);
    if (event.tool_name) {
      if (event.tool_call_id && event.item?.kind !== "tool_start") saved.callIds.add(event.tool_call_id);
      continue;
    }
    if (isReasoningEvent(event)) {
      saved.newestAgentAt = Math.max(saved.newestAgentAt, stamp);
      saved.thoughts.push({ at: stamp, text: squash(stripLegacyReasoningPrefix(event.content_text ?? "")) });
      continue;
    }
    if (event.role !== "assistant") continue;
    saved.newestAgentAt = Math.max(saved.newestAgentAt, stamp);
    if (event.content_text) saved.replies.push({ at: stamp, text: bare(event.content_text) });
  }
  saved.userAts.sort((x, y) => x - y);
  return saved;
}

/**
 * Whether a live reply's saved row is drawn. No provider names the saved row
 * on the stream (only OpenCode part ids could),
 * so the row is found by its words, or by order: the provider writes a reply
 * after everything before it, so a saved reply newer than the live one's
 * first frame is that reply or one after it. A user row is not the agent's:
 * a steer saved while the reply streams must not take it away.
 */
function replyDrawn(item: Preview, saved: Saved): boolean {
  const stamp = at(item.timestamp);
  const text = bare(item.text);
  if (saved.replies.some((reply) => reply.at > stamp || (reply.text.length > 1 && (reply.text.startsWith(text) || text.startsWith(reply.text))))) {
    return true;
  }
  // Never saved (an interrupted reply): the agent has since answered a later message.
  const nextUser = saved.userAts.find((userAt) => userAt > stamp);
  return nextUser !== undefined && saved.newestAgentRowAt > nextUser;
}

function drawn(item: Preview, saved: Saved): boolean {
  const kind = transcriptPreviewKind(item);
  const stamp = at(item.timestamp);
  if (kind === "reply") return replyDrawn(item, saved);
  if (saved.newestAgentAt > stamp) return true;
  if (isCall(item)) return saved.callIds.has(item.tool_call_id ?? "");
  // A thought: its saved row in this turn, by its words, whatever the saved row's time.
  const opening = squash(stripLegacyReasoningPrefix(item.text ?? "")).slice(0, 40);
  const turnStart = saved.userAts.filter((userAt) => userAt <= stamp).at(-1) ?? 0;
  if (saved.thoughts.some((thought) => thought.at >= turnStart && thought.text.includes(opening))) {
    return true;
  }
  // Never saved (an interrupted or withheld thought): the agent has since answered a later message.
  const nextUser = saved.userAts.find((userAt) => userAt > stamp);
  return nextUser !== undefined && saved.newestAgentRowAt > nextUser;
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
    // Keyed by its first frame: Claude, Pi and OMP Helm number every message's frames from 1, so the
    // stream's number alone gave two live replies one row id.
    return [
      liveEvent(item, {
        id: `synthetic:live-reply:${item.timestamp}:${item.event_id}`,
        role: item.role || "assistant",
        event_origin: "live_provisional",
        content_text: item.text,
      }),
    ];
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
 * sent them, each where its saved row will sort, so the saved row takes its
 * place. Most providers stamp a row when they write it, after its last word:
 * a row the page has while an item is live was written first and sorts above
 * it, a steer saved mid-reply included, so live items go last. A provider in
 * SAVED_AT_START_PROVIDERS stamps the item when it started: it goes before the
 * first saved user row newer than its first frame. Calls only with `rows`;
 * thoughts with `thoughts` (defaulting to `rows`); replies always.
 */
export function withLive(
  items: AgentSessionProjectionItem[],
  held: readonly HeldPreview[],
  sessionId: string,
  { rows, thoughts = rows, runEnded = false, provider }: { rows: boolean; thoughts?: boolean; runEnded?: boolean; provider?: string | null },
): AgentSessionProjectionItem[] {
  const shown = held.filter((item) => {
    const kind = transcriptPreviewKind(item);
    return kind === "reply" || (kind === "thinking" ? thoughts : rows);
  });
  if (shown.length === 0) return items;
  // OpenCode and Antigravity stamp saved replies at start; other providers
  // stamp at write/completion (except OMP over Cursor, which flushes the whole
  // turn at turn end, so OMP replies stay at the tail).
  const anchorAt = (item: HeldPreview): number | null => {
    if (SAVED_AT_START_PROVIDERS.has(provider ?? "")) return at(item.timestamp);
    if (provider !== "omp" && transcriptPreviewKind(item) === "reply" && item.is_complete === true) {
      return at(item.completed_at ?? item.timestamp);
    }
    return null;
  };
  const users: Array<{ index: number; at: number }> = [];
  if (shown.some((item) => anchorAt(item) !== null)) {
    items.forEach(({ event }, index) => {
      if (event?.role === "user" && !isLivePreviewEvent(event)) users.push({ index, at: at(event.timestamp) });
    });
  }
  const before = new Map<number, AgentSessionProjectionItem[]>();
  for (const item of shown) {
    const stamp = anchorAt(item);
    const index = stamp !== null
      ? (users.find((user) => user.at > stamp)?.index ?? items.length)
      : items.length;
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
