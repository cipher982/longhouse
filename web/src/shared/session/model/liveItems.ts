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
 * live call waits for exactly that row, however late it lands. Pi and OMP name
 * a call once (`toolCallId`) for the stream, the `tool_execution_start` record
 * and the saved message; Claude by its `toolu_` id. Another provider may save a
 * call under another id (a Codex `exec` script and the command it runs), so
 * there a live call also gives way by order and by text (`callCovered`).
 */
const SAME_CALL_ID_PROVIDERS: ReadonlySet<string> = new Set(["claude", "omp", "pi"]);
/** A live call's first frame can trail its saved row's stamp by a little. */
const SAME_CALL_MS = 10_000;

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
 */
export function holdLive(
  held: readonly HeldPreview[],
  preview: Preview | null | undefined,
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
  const id = preview.tool_call_id;
  if (!id || !preview.tool_name) return held;
  const index = held.findIndex((item) => isCall(item) && item.tool_call_id === id);
  return index < 0 ? [...held, preview] : grow(held, index, preview);
}

/** What the saved rows say, read once per pass: every held item is checked against it. */
interface Saved {
  /** Calls saved in full. A provisional start OMP saves mid-turn says less than the live call, so it is not one. */
  callIds: Set<string>;
  /** Saved calls with no result yet: behind a live call that finished. */
  runningIds: Set<string>;
  calls: Array<{ at: number; text: string; runsScript: boolean }>;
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
  const saved: Saved = { callIds: new Set(), runningIds: new Set(), calls: [], newestAgentAt: 0, newestAgentRowAt: 0, userAts: [], replies: [], thoughts: [] };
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
      // A start says "running" for as long as the page holds it, so it never speaks for the full row beside it.
      if (event.tool_call_id && event.tool_call_state === "running" && event.item?.kind !== "tool_start") saved.runningIds.add(event.tool_call_id);
      if (event.role === "assistant") saved.calls.push({ at: stamp, text: callText(event), runsScript: event.tool_name === "exec" && event.tool_call_state === "running" });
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

/** What a call does, in the server's words: the same for its live frame and its saved row. */
const callText = (call: Pick<AgentEvent, "tool_name" | "tool_target" | "tool_intent">) =>
  squash(call.tool_target || call.tool_intent || call.tool_name);

/**
 * Whether a saved call under another id stands for this live one: a Codex
 * `exec` script still running around it, a call written after it started, or
 * the same words just before.
 */
function callCovered(item: Preview, saved: Saved): boolean {
  const stamp = at(item.timestamp);
  const turnStart = saved.userAts.filter((userAt) => userAt <= stamp).at(-1) ?? 0;
  return saved.calls.some(
    (call) =>
      call.at >= turnStart &&
      (call.runsScript || call.at >= stamp || (call.text === callText(item) && call.at >= stamp - SAME_CALL_MS)),
  );
}

function drawn(item: Preview, saved: Saved, sameCallIds: boolean): boolean {
  const kind = transcriptPreviewKind(item);
  const stamp = at(item.timestamp);
  if (kind === "reply") return replyDrawn(item, saved);
  // Never saved (an interrupted call, a withheld thought): the agent has since answered a later message.
  const nextUser = saved.userAts.find((userAt) => userAt > stamp);
  if (nextUser !== undefined && saved.newestAgentRowAt > nextUser) return true;
  // Rows can commit out of order, so what the agent said next does not stand for the call: `withLive` draws the call above it.
  if (isCall(item)) {
    const id = item.tool_call_id ?? "";
    if (saved.callIds.has(id)) return !(FINAL.has(item.tool_call_state ?? "") && saved.runningIds.has(id));
    return !sameCallIds && callCovered(item, saved);
  }
  if (saved.newestAgentAt > stamp) return true;
  // A thought: its saved row in this turn, by its words, whatever the saved row's time.
  const opening = squash(stripLegacyReasoningPrefix(item.text ?? "")).slice(0, 40);
  const turnStart = saved.userAts.filter((userAt) => userAt <= stamp).at(-1) ?? 0;
  return saved.thoughts.some((thought) => thought.at >= turnStart && thought.text.includes(opening));
}

/** Whether every call row the page will get carries its live call's id. An unknown provider is not guessed at. */
const hasSameCallIds = (provider: string | null | undefined) => !provider || SAME_CALL_ID_PROVIDERS.has(provider);

export function unsavedLive(
  held: readonly Preview[],
  items: readonly AgentSessionProjectionItem[],
  provider?: string | null,
): readonly Preview[] {
  if (held.length === 0) return held;
  const saved = readSaved(items);
  const next = held.filter((item) => !drawn(item, saved, hasSameCallIds(provider)));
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

function liveEvents(item: Preview, stoppedAt: number): AgentEvent[] {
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
  // An agent that stopped after this call started is not running it: its saved row is on the way, or never comes.
  const held = item.tool_call_state ?? "running";
  const state = held === "running" && stoppedAt >= at(item.timestamp) ? "completed" : held;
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
  if (state === "running") return [{ ...call, tool_output_text: item.tool_output_text ?? null }];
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
 * first saved user row newer than its first frame. `repliesOnly` is
 * for a session whose work is over; `stoppedAt` is when the agent was last
 * known to be at rest.
 */
export function withLive(
  items: AgentSessionProjectionItem[],
  held: readonly HeldPreview[],
  sessionId: string,
  { repliesOnly = false, stoppedAt = 0, provider }: { repliesOnly?: boolean; stoppedAt?: number; provider?: string | null } = {},
): AgentSessionProjectionItem[] {
  const shown = repliesOnly ? held.filter((item) => transcriptPreviewKind(item) === "reply") : held;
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
  // Rows can commit out of order: what the agent did after the item's first
  // frame sorts below it, even when it is saved first.
  const didNext = (item: HeldPreview): number => {
    const index = items.findIndex(({ event }) =>
      event?.role === "assistant" && !isLivePreviewEvent(event) && at(event.timestamp) > at(item.timestamp));
    return index < 0 ? items.length : index;
  };
  // A call whose start is saved has its place: the live copy fills that row in
  // and never stands in for it. A second row would leave the server's order,
  // and what the server placed by that order (an input) would move with it. So
  // does the live end of a call whose saved row still says it runs.
  const startAt = new Map<string, number>();
  items.forEach(({ event }, index) => {
    const isUnfinished = event?.item?.kind === "tool_start" || (event?.role === "assistant" && event.tool_name && event.tool_call_state === "running");
    if (isUnfinished && event?.tool_call_id) startAt.set(event.tool_call_id, index);
  });
  const filled = new Map<number, AgentSessionProjectionItem[]>();
  const before = new Map<number, AgentSessionProjectionItem[]>();
  for (const item of shown) {
    const start = isCall(item) ? startAt.get(item.tool_call_id ?? "") : undefined;
    if (start !== undefined) {
      const row = items[start];
      const [call, ...result] = liveEvents(item, stoppedAt);
      filled.set(start, [
        {
          ...row,
          event: {
            ...row.event!,
            tool_call_state: call.tool_call_state,
            tool_input_json: call.tool_input_json ?? row.event!.tool_input_json,
            tool_output_text: call.tool_output_text ?? row.event!.tool_output_text,
            tool_intent: call.tool_intent ?? row.event!.tool_intent,
            tool_intent_source: call.tool_intent ? call.tool_intent_source : row.event!.tool_intent_source,
            tool_target: call.tool_target ?? row.event!.tool_target,
          },
        },
        ...result.map((event) => ({ kind: "event" as const, session_id: row.session_id, timestamp: event.timestamp, event })),
      ]);
      continue;
    }
    const stamp = anchorAt(item);
    const index = Math.min(
      didNext(item),
      stamp !== null ? (users.find((user) => user.at > stamp)?.index ?? items.length) : items.length,
    );
    let slot = before.get(index);
    if (!slot) before.set(index, (slot = []));
    for (const event of liveEvents(item, stoppedAt)) slot.push({ kind: "event", session_id: sessionId, timestamp: event.timestamp, event });
  }
  const out: AgentSessionProjectionItem[] = [];
  items.forEach((item, index) => {
    const slot = before.get(index);
    if (slot) out.push(...slot);
    out.push(...(filled.get(index) ?? [item]));
  });
  out.push(...(before.get(items.length) ?? []));
  return out;
}

/** A Codex script whose commands nothing names yet: Codex records a command only when it ends (`codex:exec:script`). */
const isUnnamedScript = (event: AgentEvent) => event.tool_presentation?.rule_id === "codex:exec:script";

/**
 * The rows with what the live call says on the saved row that runs it: its
 * output so far, and, for a script that names no command, the command running
 * in it. The row is the one with the call's id, else its words, else the only
 * one running.
 */
export function withLiveOutput(items: AgentSessionProjectionItem[], preview: Preview | null | undefined): AgentSessionProjectionItem[] {
  if (!preview || !isCall(preview) || preview.tool_call_state !== "running" || preview.is_stale) return items;
  const running = items.filter(({ event }) => event?.role === "assistant" && event.tool_call_state === "running" && event.tool_name);
  const target =
    running.find(({ event }) => event!.tool_call_id === preview.tool_call_id) ??
    running.filter(({ event }) => callText(event!) === callText(preview)).at(-1) ??
    (running.length === 1 ? running[0] : undefined);
  if (!target) return items;
  const event = target.event!;
  const over: Partial<AgentEvent> = {};
  const output = preview.tool_output_text;
  if (output?.trim() && output !== event.tool_output_text) over.tool_output_text = output;
  // A command started before the script is an earlier script's, still going in the background.
  if (isUnnamedScript(event) && preview.tool_target && at(preview.timestamp) >= at(event.timestamp)) {
    over.tool_name = preview.tool_name;
    over.tool_presentation = null;
    over.tool_intent = preview.tool_intent ?? null;
    over.tool_intent_source = preview.tool_intent_source ?? null;
    over.tool_target = preview.tool_target;
  }
  if (Object.keys(over).length === 0) return items;
  return items.map((item) => (item === target ? { ...item, event: { ...event, ...over } } : item));
}
