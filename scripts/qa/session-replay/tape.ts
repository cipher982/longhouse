/**
 * A tape is a session turn as a sequence of server facts: what the stream said
 * and which rows the transcript served, in order. Two sources make one:
 *
 * - `tapeFromItems`: any stored transcript, replayed at a compressed clock with
 *   the live previews a running turn would have sent. Works for every provider
 *   and every session on a host, with no live capture.
 * - the generated tapes in `states.ts`: one per UI state.
 *
 * `faults.ts` turns one tape into the same turn on a bad day.
 */
import { hydrateLiteProjection } from "../../../web/src/shared/api/liteTranscript";
import type { AgentEvent, AgentSessionProjectionItem } from "../../../web/src/shared/api/agents";

export type Item = AgentSessionProjectionItem;

export type Step =
  | { kind: "header"; usage: boolean }
  | { kind: "state_delta" }
  /** The server's work claim: what the dock may say. `null` lead: thinking. */
  | { kind: "activity"; state: "thinking" | "executing" | "quiescent"; headline?: string; waiting?: "question" | "approval"; agents?: string[]; /** The agent stopped to wait on this background task. */ waitsOn?: { id: string; description: string }; planDone?: number; planTotal?: number; /** Present this state key as is. */ present?: string }
  /** A provisional frame (tool, thinking or reply text) ahead of its saved row. */
  | { kind: "preview"; preview: Preview }
  /**
   * Saved rows. `served: false` is a host that saved them and serves nothing. `wakeDelayMs`: the rows are served at
   * once but their wake reaches the page that much later, after the wakes of later commits (tapes with `revisions`).
   */
  | { kind: "ingest"; items: Item[]; served?: boolean; wakeDelayMs?: number }
  /** Full server-projected workspace + subagent checkpoint (from fidelity witness export). */
  | {
      kind: "workspace_snapshot";
      checkpoint?: string;
      session_state?: Record<string, unknown>;
      pending_background_agent_count?: number | null;
      usage_latest?: Record<string, unknown> | null;
      items?: Item[];
      subagents?: Array<Record<string, unknown>>;
    }
  | { kind: "draft"; text: string }
  | { kind: "send"; text: string }
  | { kind: "drop-stream" }
  | { kind: "reconnect" }
  /** The host restarts: the stream drops and comes back from a new server process (a new runtime epoch). */
  | { kind: "restart" }
  /** The host rewrites stored rows (a Claude settle pass) and stops serving these; a rewrite wake follows. */
  | { kind: "rewrite"; hide: Array<AgentEvent["id"]> }
  /**
   * The host rebuilds the session into a new render generation (a parser revision, a host render): every row keeps its
   * id and gets a new cursor. A cursor from the old generation still reads where its row kept its place; `moved` is a
   * rebuild where no row kept its place (Cursor's store render renumbers positions), so every old cursor is refused.
   */
  | { kind: "rebuild"; moved?: boolean };

export interface Preview {
  kind: "tool" | "subagent" | "thinking" | "reply";
  text: string;
  /** The stream's number for the frame; Claude, Pi and OMP Helm count each message's frames from 1. Unset: a fresh number per frame. */
  event_id?: number;
  tool_name?: string;
  tool_call_id?: string;
  tool_call_state?: "running" | "completed";
  tool_intent?: string | null;
  tool_intent_source?: "authored" | "derived" | null;
  tool_target?: string | null;
  tool_output_text?: string | null;
  timestamp: string;
}

export interface Tape {
  name: string;
  about: string;
  provider: string;
  /** Rows on the page before the first step. */
  before: Item[];
  /** The session is new: the page opens on `before` alone, without the fixture's history. */
  fresh?: boolean;
  /** Subagent children served on `/subagents` when the tape includes delegated workers. */
  subagents?: Array<Record<string, unknown>>;
  steps: Array<{ at: number; step: Step }>;
  /** Where the reader is: following the bottom, or scrolled up into the history. */
  reader?: "pinned" | "away";
  viewport?: { width: number; height: number };
  /** A card (question, approval) is allowed to change the dock's height. */
  dockMayGrow?: boolean;
  /** The sent text, when the tape sends one. */
  sends?: string;
  /** The send enters the running turn: the host keeps its input row at the tail until the transcript has it. */
  steers?: boolean;
  /** The host serves the transcript in pages of this many rows; unset serves it whole. */
  pageSize?: number;
  /**
   * The host speaks transcript revisions as a Runtime Host does: every page and wake carries one, and an ingest wake
   * carries the rows its commit added (rows on the wake) instead of a pushed delta.
   */
  /** Rows commit out of order; the host still serves them in the order they happened. */
  outOfOrder?: boolean;
  revisions?: boolean;
}

/** Tape time zero. The player shifts every stamp at or after it to the moment it plays. */
export const TAPE_EPOCH = Date.parse("2030-01-01T00:00:00Z");

export const isCall = (event: AgentEvent | null | undefined): event is AgentEvent =>
  Boolean(event && event.role === "assistant" && event.tool_name);

const isThought = (event: AgentEvent) =>
  event.interaction_kind === "provider_reasoning" || event.item?.kind === "reasoning";

/**
 * Replay a stored turn. Real gaps are squeezed into [minMs, maxMs], so a
 * two-hour turn plays in seconds and a burst stays a burst.
 */
export function tapeFromItems(
  name: string,
  provider: string,
  items: Item[],
  { from, limit = 120, minMs = 60, maxMs = 350 }: { from: number; limit?: number; minMs?: number; maxMs?: number },
): Tape {
  const before = items.slice(0, from);
  const turn = items.slice(from, from + limit);
  const steps: Tape["steps"] = [];
  let at = 300;
  let last = Number.NaN;
  // A result settles its call, as the server's page does.
  const calls = new Map<AgentEvent["id"], Item>();
  for (const stored of turn) {
    const stamp = new Date(TAPE_EPOCH + at).toISOString();
    const item: Item = { ...stored, timestamp: stamp, event: stored.event ? { ...stored.event, timestamp: stamp } : stored.event };
    const event = item.event;
    const ms = Date.parse(stored.timestamp);
    const gap = Number.isFinite(ms) && Number.isFinite(last) ? ms - last : minMs;
    if (Number.isFinite(ms)) last = ms;
    at += Math.min(maxMs, Math.max(minMs, gap / 20));
    if (isCall(event)) {
      calls.set(event.id, item);
      const headline = event.tool_intent ?? event.tool_name!;
      steps.push({ at, step: { kind: "activity", state: "executing", headline } });
      steps.push({ at: at + 5, step: { kind: "preview", preview: toolPreview(event, "running") } });
      at += 40;
      steps.push({ at, step: { kind: "ingest", items: [{ ...item, event: { ...event, tool_call_state: "running" } }] } });
      continue;
    }
    if (event && isThought(event) && event.content_text) {
      steps.push({ at, step: { kind: "activity", state: "thinking" } });
      steps.push({ at: at + 5, step: { kind: "preview", preview: { kind: "thinking", text: event.content_text, timestamp: event.timestamp } } });
      at += 60;
    } else if (event?.role === "assistant" && event.content_text) {
      const text = event.content_text;
      for (const part of [0.3, 0.7, 1]) {
        steps.push({ at, step: { kind: "preview", preview: { kind: "reply", text: text.slice(0, Math.ceil(text.length * part)), timestamp: event.timestamp } } });
        at += 40;
      }
    }
    const call = event?.role === "tool" && turn.find((other) => isCall(other.event) && other.event.tool_call_id === event.tool_call_id);
    const settled = call && calls.get(call.event!.id);
    steps.push({ at, step: { kind: "ingest", items: settled ? [settled, item] : [item] } });
  }
  steps.push({ at: at + 300, step: { kind: "activity", state: "quiescent" } });
  return { name, about: `${provider}: ${turn.length} stored rows replayed`, provider, before, steps };
}

export function toolPreview(event: AgentEvent, state: "running" | "completed", output?: string): Preview {
  return {
    kind: "tool",
    text: event.tool_intent ?? event.tool_name!,
    tool_name: event.tool_name!,
    tool_call_id: event.tool_call_id ?? undefined,
    tool_call_state: state,
    tool_target: event.tool_target ?? null,
    tool_intent_source: event.tool_intent_source ?? null,
    tool_intent: event.tool_intent ?? null,
    tool_output_text: output ?? null,
    timestamp: event.timestamp,
  };
}

interface Capture {
  sessionId?: string;
  workspace: { session: { id: string; provider: string }; projection: { items: Item[] } };
  stream?: Array<{ atMs: number; event: string; data: any }>;
}

/**
 * A capture-live-status.ts file. What the host streamed while it ran plays as
 * it came; a capture of a quiet session replays its newest turn instead.
 */
export function tapeFromCapture(name: string, capture: Capture, limit: number): Tape {
  const { session, projection } = capture.workspace;
  const steps: Tape["steps"] = [];
  for (const { atMs, event, data } of capture.stream ?? []) {
    const at = atMs + 300;
    if (event === "workspace_changed" && data.transcript_preview) {
      const preview = data.transcript_preview;
      steps.push({ at, step: { kind: "activity", state: preview.kind === "thinking" ? "thinking" : "executing", headline: preview.tool_intent ?? undefined } });
      steps.push({ at: at + 5, step: { kind: "preview", preview: { ...preview, kind: preview.kind ?? (preview.tool_name ? "tool" : "reply") } } });
    } else if (event === "projection_delta") {
      steps.push({ at, step: { kind: "ingest", items: hydrateLiteProjection(data.delta).items } });
    }
  }
  if (steps.length > 0) {
    steps.push({ at: steps[steps.length - 1].at + 500, step: { kind: "activity", state: "quiescent" } });
    return { name, about: `${session.provider}: recorded stream`, provider: session.provider, before: projection.items, steps };
  }
  const items = projection.items;
  // The longest turn in the capture is the hardest one to keep calm.
  const asks = items.flatMap((item, index) => (item.event?.role === "user" ? [index] : []));
  const length = (at: number) => (asks.find((next) => next > at) ?? items.length) - at;
  const from = asks.reduce((best, at) => (length(at) > length(best) ? at : best), asks[0] ?? Math.max(0, items.length - limit));
  return tapeFromItems(name, session.provider, items, { from, limit });
}

/**
 * Load either a prebuilt tape JSON (e.g. exported by `fidelity_witness.py`)
 * or a `capture-live-status.ts` capture file.
 */
export function tapeFromFile(name: string, raw: any, limit: number): Tape {
  if (raw && Array.isArray(raw.steps) && !raw.workspace) {
    return {
      name: typeof raw.name === "string" && raw.name ? raw.name : name,
      about: typeof raw.about === "string" && raw.about ? raw.about : `${raw.provider ?? "claude"}: witness replay`,
      provider: typeof raw.provider === "string" && raw.provider ? raw.provider : "claude",
      before: Array.isArray(raw.before) ? raw.before : [],
      subagents: Array.isArray(raw.subagents) ? raw.subagents : undefined,
      steps: raw.steps,
      dockMayGrow: raw.dockMayGrow ?? true,
    };
  }
  return tapeFromCapture(name, raw as Capture, limit);
}
