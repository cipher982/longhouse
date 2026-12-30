// The row contract: what `presentTranscript` (shared/session/model) produces
// and the renderer draws. Every field is optional here because the renderer
// treats a missing one exactly like an empty one. Native sends served events
// plus an overlay (`TranscriptProjection`), not rows.

import type { AgentSessionProjectionItem, SessionEventBody } from "@/shared/api/agents";
import type { Worker } from "@/shared/session/model/agentWave";
import type { SubagentChild } from "@/shared/session/model/types";

export interface MediaRef {
  sha256?: string;
  url?: string | null;
  blobUrl?: string | null;
  uploadUrl?: string;
  mediaState?: string;
  mimeType?: string | null;
  width?: number | null;
  height?: number | null;
}

export interface ToolCall {
  id?: string;
  atMs?: number;
  title?: string;
  subtitle?: string;
  status?: string;
  duration?: string | null;
  input?: string | null;
  rawInput?: string | null;
  output?: string | null;
  media?: MediaRef[] | null;
  diff?: DiffLine[] | null;
  startedAtMs?: number | null;
  toolIntent?: string | null;
  bodyCursors?: string[] | null;
  bodyState?: string | null;
}

export interface DiffLine {
  kind: string;
  text?: string;
}

export interface Subagent {
  sessionId: string;
  label: string;
  toolCalls: number;
  agentType?: string | null;
  description?: string | null;
  liveStatus?: string | null;
  isFork?: boolean | null;
  depth?: number | null;
  durationMs?: number | null;
  totalTokens?: number | null;
}

export interface TurnEnd {
  label: string;
  doneAt: string;
  tone?: "completed" | "pending" | "stopped" | "error";
  pendingAgents?: number;
  details?: string[];
}

export interface CommandPresentation {
  name: string;
  token: string;
  bodyAfterToken: string;
  tone: "wait" | "ok" | "warn" | "bad";
  spinner?: boolean;
  dot?: boolean;
  label?: string | null;
  popoverTitle?: string | null;
  popoverDescription?: string | null;
  popoverSource?: string | null;
}

export interface GoalEndPresentation {
  outcome: "complete" | "cancelled";
  text: string;
}

export interface AttachmentSummary {
  filename?: string | null;
  mimeType?: string | null;
  byteSize?: number | null;
  /** A small data: URL the phone made from the bytes it is sending. */
  thumbDataUrl?: string | null;
}

/** One agent under the live line, as drawn (`agents.ts`). */
export interface AgentView {
  key: string;
  /** Its own transcript; absent until that arrives. */
  sessionId: string | null;
  title: string;
  depth: number;
  state: string;
  words: string | null;
  /** What it does right now, in one line, when it has no tail. */
  step: string | null;
  startedMs: number | null;
  took: string | null;
  isOpen: boolean;
  isClosing: boolean;
  said: { kind: string; title: string | null; text: string } | null;
  calls: { key: string; name: string | null; text: string; isCommand: boolean; tone: string; outcome: string | null; startedMs: number | null }[];
}

export interface AgentList {
  rows: AgentView[];
  /** "3 more working", for those without a row. */
  more: string | null;
  isOver: boolean;
  /** Only its room is left. */
  hasRested: boolean;
}

/** What the agent is on right now (shared/session/model/liveStep.ts). */
export interface LiveRow {
  step: "tool" | "writing" | "background" | "thinking" | "rest";
  /** Changes when the step does. */
  key: string;
  text: string;
  /** `text` is a literal command, drawn after a `$`. */
  isCommand?: boolean;
  note?: string | null;
  sinceMs?: number | null;
  timeoutSeconds?: number | null;
  calls: { text: string | null; target: string | null; isCommand: boolean; output: string | null }[];
  /** The agents it started, listed under the line. */
  agents?: AgentList;
}

export interface TranscriptItem {
  id: string;
  kind: string;
  /** Epoch milliseconds when it happened, or started. */
  atMs?: number;
  /** The clock time drawn on the row, where one is due (`rowTimes.ts`). */
  time?: string;
  role?: string | null;
  title?: string | null;
  subtitle?: string | null;
  body?: string | null;
  fullBody?: string | null;
  collapsed?: boolean;
  /** An assistant message still being written; it has no whole text to copy yet. */
  streaming?: boolean;
  /** Tool rows: running, done, failed, `exit N`, dropped or orphan. */
  status?: string | null;
  duration?: string | null;
  input?: string | null;
  /** A call that writes the agent's plan; its input renders as the plan. */
  plan?: boolean;
  output?: string | null;
  calls?: ToolCall[];
  origin?: string | null;
  media?: MediaRef[] | null;
  /** Bounded attachment metadata for optimistic submitted rows; bytes stay native. */
  attachments?: AttachmentSummary[] | null;
  /** A failed submitted row the provider never read: the app can send it again. */
  canRetry?: boolean | null;
  /** A steer the provider holds and can take now by cutting its reply. */
  canDeliverNow?: boolean | null;
  /** A submitted row's receipt mark: sending, saved, delivered or failed. */
  receipt?: string | null;
  attachedImages?: number | null;
  attachmentThumbs?: string[] | null;
  failurePreview?: string | null;
  diff?: DiffLine[] | null;
  subagents?: Subagent[] | null;
  subagentSummary?: string | null;
  turnEnd?: TurnEnd | null;
  /** Marks a background-completion wake notice. */
  wake?: boolean;
  /** Cursors of events a lite page sent as previews; expanding asks native for the full bodies. */
  bodyCursors?: string[] | null;
  /** "preview", "loading", "failed" or "unavailable" while bodyCursors is set. */
  bodyState?: string | null;
  /** Assistant message phase (commentary vs final_answer). */
  phase?: string | null;
  /** Claude encrypted thinking block without plaintext. */
  reasoningWithheld?: boolean | null;
  /** Structured task notification completion payload. */
  taskNotification?: Record<string, unknown> | null;
  /** Every notice of one background task, as one row (shared/session/model summarizeTaskStream). */
  taskStream?: TranscriptTaskStream | null;
  /** Raw text of Antigravity stop notices the server judged routine: agy restarted between turns, nothing ran. */
  routineNotices?: string[] | null;
  /** Count from "Waiting for N background agents to finish". */
  waitingBackgroundAgents?: number | null;
  /** Provider API error / retry banner metadata. */
  apiError?: Record<string, unknown> | null;
  /** Provider-emitted tool intent caption. */
  toolIntent?: string | null;
  /** Epoch milliseconds when a running tool started (for live timers). */
  startedAtMs?: number | null;
  /** A tool or activity row that trails under a commentary or reasoning leader. */
  narrationTrail?: boolean;
  /** Rows stacked in a `steps` row (`stackSteps.ts`). */
  steps?: TranscriptItem[];
  /** The line that closes the transcript (`live` rows). */
  live?: LiveRow | null;
  /** Slash-command chip, receipt line and tap-for-details info on a user row. */
  command?: CommandPresentation | null;
  /** Divider shown under an assistant reply that ended an active `/goal`. */
  goalEnd?: GoalEndPresentation | null;
}

/** A row native owns (a send, a served receipt or a Longhouse notice) and where it stands. */
export interface OverlayRow {
  row: TranscriptItem;
  /**
   * The input row (`kind: "input"` in `projection.items`) for this row, by
   * its identity (`inputItemIdentity`): it stands where the server put that
   * row, among the rows or below every row. Absent, or a row the loaded pages
   * lack: after the transcript, above a live reply that may be answering it.
   */
  inputId?: string | null;
  /** When it was sent; orders a queued send against the live reply. */
  createdAtMs: number;
  /** `submitting`, `working`, `sent`, `queued`, `noAnswer`, `notSent`, `failed` or `needsUserDecision`. */
  phase: string;
}

export interface LiteBodiesPayload {
  bodies?: SessionEventBody[];
  loading?: string[];
  failed?: string[];
  unavailable?: string[];
}

/** Native's reading of the session's state (`TranscriptWork` in WebTranscriptPayloadBuilder.swift). */
export interface TranscriptWork {
  working: boolean;
  waiting: boolean;
  turnStartedAt?: string | null;
  thinkingLabel?: string | null;
  /** The registry of background work: when it was read, and what it lists. */
  registryObservedAt?: string | null;
  tasks?: { id: string; status: string; description?: string | null; startedAt?: string | null }[];
  /** Subagents at work, and those of this turn that are back. */
  agents?: Worker[];
}

/** Served events and native state: the renderer builds the rows. */
export interface TranscriptProjection {
  timeZone?: string;
  hourCycle?: "h12" | "h23";
  items: AgentSessionProjectionItem[];
  subagents?: SubagentChild[];
  serverUrl?: string | null;
  provider?: string | null;
  /** The agent is known to be at rest: a call still marked running here is not. */
  atRest?: boolean;
  /** The agent's state, for the line that closes an open session's transcript. */
  work?: TranscriptWork | null;
  liteBodies?: LiteBodiesPayload;
  overlay?: OverlayRow[];
  /** The newest rows of the agents' own transcripts, by session id. */
  agentTails?: Record<string, AgentSessionProjectionItem[]>;
}

export interface TranscriptPayload {
  errorMessage?: string | null;
  /** Ready rows (tests and the stability harness). */
  items?: TranscriptItem[];
  /** What native sends. Wins over `items` when both are present. */
  projection?: TranscriptProjection;
}

/** Stage timings `renderTranscript` returns synchronously. */
export interface RenderMetrics {
  decode_ms: number;
  present_ms: number;
  html_ms: number;
  dom_ms: number;
  row_count: number;
  latest_item_id: string | null;
  stick_to_bottom: boolean;
  reading_memory: {
    atBottom: boolean;
    seenThrough: number | null;
    rowId: string | null;
    rowOffset: number;
  } | null;
}

/** Timings `waitForTranscriptFrame` resolves once the frame painted. */
export interface FrameMetrics {
  raf_ms: number;
  total_ms: number;
}

/** One background task's notices, times already formatted for the reader's clock. */
export interface TranscriptTaskStream {
  kind: string | null;
  label: string;
  count: number;
  /** "17:48" or "17:48–18:01". */
  range: string;
  latest: string | null;
  status: string | null;
  failed: number;
  /** Older entries left out of a very long stream; every event stays on the web. */
  omitted: number;
  entries: { id: string; time: string; line: string; body: string | null; repeat: number }[];
}
