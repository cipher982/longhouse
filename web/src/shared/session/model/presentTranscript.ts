import { instantMs } from "@/shared/lib/dateUtils";
import { messagePreview } from "./messagePreview";
/**
 * One presentation model for the iOS transcript embed.
 *
 * `presentTranscript` runs the shared `buildTimelineModel` over served
 * projection items and maps the result to the embed's row contract
 * (`TranscriptItem`). It replaces the Swift pair `TimelineBuilder` and
 * `WebTranscriptPayloadBuilder`: row mapping, background-notification merge,
 * the long-message collapse policy, turn-end copy and output truncation live
 * here so web and the embed cannot disagree about what a transcript says.
 *
 * Row ids keep the scheme Swift used (`user:`, `prose:`, `activity:` ...)
 * because the embed and native anchoring key on them.
 *
 * Rows native owns (optimistic sends, served receipts, Longhouse notices)
 * come in as the overlay: each one either stands where the server placed its
 * input row (`inputs=rows`, the same placement the web draws) or waits at the
 * tail.
 */

import type {
  AgentEvent,
  AgentEventMediaRef,
  AgentSessionProjectionItem,
  AgentToolPresentation,
  SessionEventBody,
} from "@/shared/api/agents";
import type {
  CommandPresentation,
  DiffLine as EmbedDiffLine,
  GoalEndPresentation,
  MediaRef,
  OverlayRow,
  Subagent as EmbedSubagent,
  ToolCall,
  TranscriptItem,
  TranscriptTaskStream,
  TurnEnd,
} from "@/embeds/ios-transcript/types";
import {
  classifyOwnerText,
  describeCommandReceipt,
  formatGoalDuration,
  stripGoalEndMarkers,
} from "../slashCommands";
import { isRoutineStopNotice, summarizeTaskStream } from "./providerNotice";
import { describeCompaction } from "./compaction";
import { collapseUnchanged, lineDiff } from "./diff";
import { stripLegacyReasoningPrefix } from "./thoughtProse";
import { getEditStat, formatEditStat } from "./editSummary";
import { formatTurnDuration, inputAttachmentUrls, withoutImageTokenLines } from "./formatters";
import { isActiveWorker, isBackThisTurn, type Worker } from "./agentWave";
import { flattenSubagentTree, subagentLabel, summarizeSubagents } from "./subagents";
import { inputItemIdentity } from "./inputRows";
import { anchoredIndex, splitInputRows, type SplitProjection } from "./inputRows";
import {
  buildTimelineModel,
  formatActivitySummary,
  formatToolInput,
  getFailurePreview,
  getToolExitCode,
  getToolIntentLabel,
  getToolSummary,
  getToolTargetText,
  isChecklistWriteInteraction,
  isEditInteraction,
  isLivePreviewEvent,
  isLivePreviewTimelineItem,
  isToolInteractionFailed,
  messagePhase,
  narrationTrail,
  timelineItemIdentity,
} from "./timelineModel";
import { resolveToolInfo } from "./toolTiers.generated";
import { newestTime, timelineItemTime } from "./readingMemory";
import {
  backgroundRunningCalls,
  callText,
  declaredTimeoutSeconds,
  LIVE_LINE_ID,
  LIVE_OUTPUT_LINES,
  liveOutput,
  liveStep,
  liveStepBesideAgents,
  AGENTS_BACK,
  type LiveStep,
  type LiveStepState,
} from "./liveStep";
import type { ActivityGroup, SubagentChild, TimelineItem, ToolInteraction } from "./types";

/**
 * A row for the embed. `narrationTrail` is the one field the embed contract
 * does not carry yet (proposed for `TranscriptItem`): set on a tool or
 * activity row that trails under a commentary or reasoning leader.
 */
export type PresentedTranscriptItem = TranscriptItem & { narrationTrail?: boolean };

/** Full tool bodies native loaded for rows a lite page cut, keyed by cursor. */
export interface LiteBodyState {
  bodies?: ReadonlyMap<string, SessionEventBody>;
  loading?: ReadonlySet<string>;
  failed?: ReadonlySet<string>;
  unavailable?: ReadonlySet<string>;
}

export interface PresentTranscriptInput {
  items: AgentSessionProjectionItem[];
  subagents?: readonly SubagentChild[];
  /** Resolves relative media URLs. */
  serverUrl?: string | null;
  /** Provider name for slash-command receipt copy. */
  provider?: string | null;
  liteBodies?: LiteBodyState;
  /** Rows native owns (optimistic inputs), merged in before wake notices collapse. */
  overlay?: OverlayRow[];
  /** What native knows of the agent's state; absent where no line closes the transcript. */
  work?: LiveStepState | null;
  /** Subagents at work, and those of this turn that are back: the live line counts them. */
  agents?: readonly Worker[];
  /** Overlay rows that stand under the live line, by row id. */
  belowLine?: ReadonlySet<string>;
  /** Clock for turn-end copy ("Turn finished 9:15 AM"). */
  now?: Date;
  /** Locale and zone for turn-end copy; the device's own when omitted. */
  locale?: string;
  timeZone?: string;
  hourCycle?: "h12" | "h23";
}

// -- Limits (payload builder) ---------------

/** A lite preview is already the collapsed row's 2+8 lines, cut one past this. */
const PREVIEW_MAX_CHARACTERS = 4_096;
const FULL_OUTPUT_MAX_CHARACTERS = 12_000;

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

/** A tool input as the web timeline shows it; nothing for an empty or absent one. */
function prettyJsonValue(value: unknown): string | undefined {
  if (value === null || value === undefined) return undefined;
  if (isRecord(value) && Object.keys(value).length === 0) return undefined;
  return formatToolInput(value) ?? undefined;
}

// -- Small helpers ------------------------------------------------------------

function trimmed(value: string | null | undefined): string | undefined {
  const text = value?.trim();
  return text ? text : undefined;
}

function presentedToolName(event: AgentEvent): string {
  return event.tool_presentation?.tool_name || event.tool_name || "Tool";
}

/** A string for a scalar input value, as Swift's `presentedToolInputString`. */
function scalarText(value: unknown): string | undefined {
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean") return String(value);
  return undefined;
}

function parseMs(timestamp: string | undefined): number | undefined {
  if (!timestamp) return undefined;
  const ms = instantMs(timestamp);
  return Number.isNaN(ms) ? undefined : ms;
}

function setIf<T extends object, K extends keyof T>(target: T, key: K, value: T[K] | null | undefined): void {
  if (value !== null && value !== undefined) target[key] = value;
}

// -- Durations and output -----------------------------------------------------

function formatToolDuration(seconds: number): string {
  if (seconds < 1) return `${Math.round(seconds * 1000)}ms`;
  if (seconds < 60) return `${seconds.toFixed(1)}s`;
  const whole = Math.floor(seconds);
  return `${Math.floor(whole / 60)}m ${whole % 60}s`;
}

function toolDuration(call: AgentEvent | null, result: AgentEvent | null): string | undefined {
  if (!call || !result) return undefined;
  const start = parseMs(call.timestamp);
  const end = parseMs(result.timestamp);
  if (start === undefined || end === undefined) return undefined;
  return formatToolDuration(Math.max(0, end - start) / 1000);
}

function cutCharacters(text: string, max: number): string {
  return Array.from(text).slice(0, max).join("");
}

/** Output sent to the embed: bounded so one huge result cannot stall WebKit. */
function truncatedOutput(event: AgentEvent | null | undefined): string | undefined {
  const text = event?.tool_output_text;
  if (!text) return undefined;
  const isPreview = event?.tool_output_truncated === true;
  const max = isPreview ? PREVIEW_MAX_CHARACTERS : FULL_OUTPUT_MAX_CHARACTERS;
  if (text.length <= max) return text;
  return `${cutCharacters(text, max)}${isPreview ? "\n… truncated …" : "\n... truncated in iOS transcript ..."}`;
}

// -- Media --------------------------------------------------------------------

function absoluteMediaUrl(raw: string | null | undefined, serverUrl: string | null | undefined): string | undefined {
  const url = raw?.trim();
  if (!url) return undefined;
  if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(url)) return url;
  if (!serverUrl) return url;
  try {
    return new URL(url, serverUrl).href;
  } catch {
    return url;
  }
}

function mediaRefs(refs: readonly AgentEventMediaRef[], serverUrl: string | null | undefined): MediaRef[] | undefined {
  const seen = new Set<string>();
  const out: MediaRef[] = [];
  for (const ref of refs) {
    const key = `${ref.sha256}:${ref.thumb_url ?? ref.blob_url}`;
    if (seen.has(key)) continue;
    seen.add(key);
    const imageLike = ref.mime_type ? ref.mime_type.startsWith("image/") : true;
    const visible =
      ref.media_state === "present" && imageLike
        ? absoluteMediaUrl(ref.thumb_url ?? ref.blob_url, serverUrl)
        : undefined;
    if (visible === undefined && ref.media_state === "present") continue;
    const media: MediaRef = { sha256: ref.sha256, mediaState: ref.media_state };
    setIf(media, "url", visible);
    setIf(media, "blobUrl", absoluteMediaUrl(ref.blob_url, serverUrl));
    setIf(media, "mimeType", ref.mime_type);
    setIf(media, "width", ref.width);
    setIf(media, "height", ref.height);
    out.push(media);
  }
  return out.length > 0 ? out : undefined;
}

// -- Turn-end copy ------------------------------------------------------------

interface ClockOptions {
  now?: Date;
  locale?: string;
  timeZone?: string;
  hourCycle?: "h12" | "h23";
  completedVerb?: string;
}

function doneAt(endedAt: string, verb: string, clock: ClockOptions): string {
  const date = parseMs(endedAt);
  if (date === undefined) return verb;
  const when = new Date(date);
  const referenceNow = clock.now ?? new Date();
  const zone = clock.timeZone ? { timeZone: clock.timeZone } : {};
  const time = when.toLocaleTimeString(clock.locale, { hour: "numeric", minute: "2-digit", hourCycle: clock.hourCycle, ...zone });
  const dayKey = (d: Date) => d.toLocaleDateString("en-CA", zone);
  if (dayKey(when) === dayKey(referenceNow)) return `${verb} ${time}`;
  const withinWeek = referenceNow.getTime() - when.getTime() < 7 * 24 * 3600 * 1000;
  const day = withinWeek
    ? when.toLocaleDateString(clock.locale, { weekday: "short", ...zone })
    : when.toLocaleDateString(clock.locale, { month: "short", day: "numeric", ...zone });
  return `${verb} ${day} ${time}`;
}

export interface FormattedTurnEnd {
  tone: "completed" | "pending" | "stopped" | "error";
  label: string;
  doneAt: string;
  pendingAgents: number | null;
}

/**
 * Shared turn-end presentation for Web (`TimelinePane`) and iOS (`presentTranscript`),
 * so both surfaces agree on copy and never show a green "done" check when background
 * agents are still running.
 */
export function formatTurnEndPresentation(
  turnEnd: NonNullable<AgentEvent["turn_end"]>,
  clock: ClockOptions = {},
): FormattedTurnEnd {
  const outcome = turnEnd.outcome?.trim().toLowerCase();
  const failed = outcome === "error" || outcome === "failed";
  const noReply = outcome === "no_reply";
  const stopped = failed || noReply || outcome === "aborted" || outcome === "interrupted";
  const pendingAgents =
    !stopped &&
    typeof turnEnd.pending_background_agents === "number" &&
    Number.isFinite(turnEnd.pending_background_agents) &&
    turnEnd.pending_background_agents > 0
      ? Math.round(turnEnd.pending_background_agents)
      : null;

  // What kept running, in the server's counted nouns: the work the turn end
  // left running, with the provider's own agent count where it writes one.
  const pendingWork = stopped
    ? null
    : (turnEnd.pending_background?.count ?? 0) > 0
      ? turnEnd.pending_background?.summary?.trim() || null
      : pendingAgents !== null
        ? `${pendingAgents} ${pendingAgents === 1 ? "agent" : "agents"}`
        : null;

  const verb = failed
    ? "Failed after"
    : noReply
      ? "Ended without a final message after"
      : stopped
        ? "Interrupted after"
        : "Worked for";
  const hook = turnEnd.stop_hook_summary?.trim();
  // A turn never takes no time: a zero duration means the producer could not
  // measure it, so the line says nothing rather than "Worked for 0s".
  const omitZeroDuration = turnEnd.duration_ms <= 0;
  const durationLabel = omitZeroDuration
    ? ""
    : `${verb} ${formatTurnDuration(turnEnd.duration_ms)}`;

  if (pendingWork !== null) {
    const endedLabel = doneAt(turnEnd.ended_at, "Turn ended", clock);
    // Past tense: the footer records the moment the turn ended. What is still
    // running now is the status strip's to say, not this line's.
    const parts = [endedLabel, `${pendingWork} kept running`];
    if (hook) parts.push(hook);
    return {
      tone: "pending",
      label: durationLabel,
      doneAt: parts.join(" · "),
      pendingAgents,
    };
  }

  const timeVerb = failed
    ? "error"
    : noReply
      ? (omitZeroDuration ? "Ended without a final message" : "stopped")
      : stopped
        ? "stopped"
        : (clock.completedVerb ?? (omitZeroDuration ? "Turn finished" : "done"));
  const base = doneAt(turnEnd.ended_at, timeVerb, clock);
  return {
    tone: failed ? "error" : stopped ? "stopped" : "completed",
    label: durationLabel,
    doneAt: hook ? `${base} · ${hook}` : base,
    pendingAgents: null,
  };
}

function turnEndFor(item: TimelineItem, clock: ClockOptions): TurnEnd | undefined {
  let turnEnd: AgentEvent["turn_end"];
  switch (item.kind) {
    case "message":
      turnEnd = item.event.turn_end;
      break;
    case "tool":
      turnEnd = item.interaction.resultEvent?.turn_end ?? item.interaction.callEvent?.turn_end;
      break;
    case "activity_group":
      for (const call of [...item.group.interactions].reverse()) {
        turnEnd = call.resultEvent?.turn_end ?? call.callEvent?.turn_end;
        if (turnEnd) break;
      }
      break;
    default:
      return undefined;
  }
  if (!turnEnd) return undefined;
  const formatted = formatTurnEndPresentation(turnEnd, { ...clock, completedVerb: "Turn finished" });
  const result: TurnEnd = {
    label: formatted.label,
    doneAt: formatted.doneAt,
  };
  if (formatted.tone === "pending") {
    result.tone = formatted.tone;
    if (turnEnd.pending_background?.details?.length) result.details = turnEnd.pending_background.details;
    if (formatted.pendingAgents !== null) {
      result.pendingAgents = formatted.pendingAgents;
    }
  } else if (formatted.tone === "error" || formatted.tone === "stopped") {
    result.tone = formatted.tone;
  }
  return result;
}

// -- Lite bodies --------------------------------------------------------------

function liteCursor(event: AgentEvent | null | undefined): string | undefined {
  if (!event) return undefined;
  if (event.lite_body?.cursor) return event.lite_body.cursor;
  return (event.tool_input_truncated || event.tool_output_truncated) && event.cursor ? event.cursor : undefined;
}

function mergedEvent(event: AgentEvent | null, lite: LiteBodyState | undefined): AgentEvent | null {
  const cursor = liteCursor(event);
  const body = cursor ? lite?.bodies?.get(cursor) : undefined;
  if (!event || !body) return event;
  return {
    ...event,
    tool_input_json: body.tool_input_json ?? event.tool_input_json,
    tool_output_text: body.tool_output_text ?? event.tool_output_text,
    tool_presentation: body.tool_presentation ?? event.tool_presentation,
    tool_input_truncated: false,
    tool_output_truncated: false,
    lite_body: undefined,
  };
}

/**
 * Loaded full bodies replace their previews before grouping, so grouping and
 * final-answer text see what the user loaded (a workflow transcript dir in a
 * tool output binds its subagents only from the full text).
 */
function withLiteBodies(
  items: AgentSessionProjectionItem[],
  lite: LiteBodyState | undefined,
): AgentSessionProjectionItem[] {
  if (!lite?.bodies?.size) return items;
  return items.map((item) => {
    const event = item.event ? mergedEvent(item.event, lite) : item.event;
    return event === item.event ? item : { ...item, event };
  });
}

function mergedInteraction(interaction: ToolInteraction, lite: LiteBodyState | undefined): ToolInteraction {
  if (!lite?.bodies?.size) return interaction;
  const callEvent = mergedEvent(interaction.callEvent, lite);
  const resultEvent = mergedEvent(interaction.resultEvent, lite);
  if (callEvent === interaction.callEvent && resultEvent === interaction.resultEvent) return interaction;
  return { ...interaction, callEvent, resultEvent, presentation: callEvent?.tool_presentation ?? interaction.presentation };
}

function bodyCursors(interactions: readonly ToolInteraction[]): string[] {
  const cursors: string[] = [];
  for (const interaction of interactions) {
    for (const event of [interaction.callEvent, interaction.resultEvent]) {
      const cursor = liteCursor(event);
      if (cursor && !cursors.includes(cursor)) cursors.push(cursor);
    }
  }
  return cursors;
}

function bodyState(cursors: readonly string[], lite: LiteBodyState | undefined): string {
  if (cursors.some((cursor) => lite?.loading?.has(cursor))) return "loading";
  if (cursors.some((cursor) => lite?.failed?.has(cursor))) return "failed";
  if (cursors.every((cursor) => lite?.unavailable?.has(cursor))) return "unavailable";
  return "preview";
}

// -- Row builders -------------------------------------------------------------

function baseRow(id: string, kind: string): PresentedTranscriptItem {
  return { id, kind, calls: [], collapsed: false };
}

function messageRow(
  id: string,
  role: "user" | "assistant",
  event: AgentEvent,
  serverUrl: string | null | undefined,
  provider: string | null | undefined,
  goalEnd: GoalEndPresentation | null = null,
): PresentedTranscriptItem {
  const rawText = event.content_text ?? "";
  const text = role === "assistant" && event.item?.goal_end ? stripGoalEndMarkers(rawText) : rawText;
  const media = mediaRefs(event.media_refs ?? [], serverUrl);
  // A provider that records the image in its own transcript (OMP, Codex)
  // gives the row a durable media copy; Longhouse's upload link is then the
  // same image a second time, so thumbs show only when no media copy exists.
  const hasMediaCopy = Boolean(media?.some((ref) => ref.url));
  const thumbs =
    role === "user"
      ? inputAttachmentUrls(event.input_origin)
          .map((url) => absoluteMediaUrl(url, serverUrl))
          .filter((url): url is string => url !== undefined)
      : [];
  // Pair only complete, ordered sets. The receipt is available immediately
  // on the sending phone and the archive outlives the receipt.
  if (role === "user" && media && thumbs.length === media.length && thumbs.length === event.input_origin?.attachment_count) {
    media.forEach((ref, index) => {
      ref.uploadUrl = thumbs[index];
    });
  }
  const showsImages = Boolean(media) || thumbs.length > 0;
  const messageText = role === "user" && showsImages ? withoutImageTokenLines(text) : text;
  const body = messagePreview(messageText);
  const collapsed = body !== messageText;
  const row = baseRow(id, "message");
  row.role = role;
  row.body = body;
  if (collapsed) row.fullBody = messageText;
  row.collapsed = collapsed;
  if (role === "user") setIf(row, "origin", event.input_origin?.authored_via);
  if (hasMediaCopy || !thumbs.length) setIf(row, "media", media);
  if (role === "user") {
    const imageCount = event.input_origin?.attachment_count ?? 0;
    if (imageCount > 0 && !hasMediaCopy) row.attachedImages = imageCount;
    if (!hasMediaCopy && thumbs.length > 0) row.attachmentThumbs = thumbs;
    const receipt = describeCommandReceipt({
      text: body,
      provider,
      itemCommand: event.item?.command ?? null,
      isLonghouseAuthored: event.input_origin?.authored_via === "longhouse",
      timestamp: event.item?.provider_time ?? event.timestamp,
    });
    if (receipt) {
      const command: CommandPresentation = {
        name: receipt.name,
        token: receipt.token,
        bodyAfterToken: receipt.bodyAfterToken,
        tone: receipt.tone,
      };
      if (receipt.spinner) command.spinner = true;
      if (receipt.dot) command.dot = true;
      if (receipt.label) command.label = receipt.label;
      if (receipt.popover) {
        command.popoverTitle = receipt.popover.title;
        if (receipt.popover.description) command.popoverDescription = receipt.popover.description;
        command.popoverSource = receipt.popover.source;
      }
      row.command = command;
    }
  } else {
    setIf(row, "phase", trimmed(messagePhase(event)));
    setIf(row, "apiError", event.api_error as Record<string, unknown> | null | undefined);
    if (goalEnd) row.goalEnd = goalEnd;
    if (isLivePreviewEvent(event)) row.streaming = true;
  }
  return row;
}

/** How many of a task's events the iOS document carries; each update re-sends the row. */
const TASK_STREAM_ENTRY_LIMIT = 100;

function clockTime(timestamp: string, clock: ClockOptions): string {
  const when = new Date(instantMs(timestamp));
  if (Number.isNaN(when.getTime())) return "";
  const zone = clock.timeZone ? { timeZone: clock.timeZone } : {};
  return when.toLocaleTimeString(clock.locale, { hour: "numeric", minute: "2-digit", hourCycle: clock.hourCycle, ...zone });
}

function taskStreamRow(members: readonly AgentEvent[], clock: ClockOptions): TranscriptTaskStream {
  const stream = summarizeTaskStream(members);
  const from = clockTime(stream.firstAt, clock);
  const to = clockTime(stream.lastAt, clock);
  const entries = stream.entries.slice(-TASK_STREAM_ENTRY_LIMIT);
  return {
    kind: stream.kind,
    label: stream.label,
    count: stream.count,
    range: from === to ? from : `${from}–${to}`,
    latest: stream.latest,
    status: stream.status,
    failed: stream.failed,
    omitted: stream.entries.length - entries.length,
    entries: entries.map((entry) => ({
      id: entry.id,
      time: clockTime(entry.timestamp, clock),
      line: entry.line,
      body: entry.body,
      repeat: entry.repeat,
    })),
  };
}

function notificationRow(
  id: string,
  text: string,
  extras: { origin?: string | null; wake?: boolean; event?: AgentEvent } = {},
): PresentedTranscriptItem {
  const row = baseRow(id, "providerNotification");
  row.body = text;
  if (extras.origin === "longhouse") row.origin = "longhouse";
  const event = extras.event;
  if (event) {
    setIf(row, "taskNotification", event.task_notification as Record<string, unknown> | null | undefined);
    setIf(row, "waitingBackgroundAgents", event.waiting_background_agents);
    setIf(row, "apiError", event.api_error as Record<string, unknown> | null | undefined);
  }
  if (extras.wake) row.wake = true;
  return row;
}

function flattenedSubagents(spawned: readonly SubagentChild[]): EmbedSubagent[] | undefined {
  if (spawned.length === 0) return undefined;
  const out: EmbedSubagent[] = [];
  for (const { child, depth } of flattenSubagentTree(spawned)) {
    const label = subagentLabel(child);
    const description = child.description?.trim();
    const entry: EmbedSubagent = { sessionId: child.session_id, label, toolCalls: child.tool_calls };
    setIf(entry, "agentType", child.agent_type);
    if (description && description !== label) entry.description = description;
    setIf(entry, "liveStatus", child.live_status);
    if (child.is_fork) entry.isFork = true;
    if (depth > 0) entry.depth = depth;
    setIf(entry, "durationMs", child.duration_ms);
    setIf(entry, "totalTokens", child.total_tokens);
    out.push(entry);
  }
  return out.length > 0 ? out : undefined;
}

function diffRows(patch: NonNullable<ReturnType<typeof getEditStat>["patch"]>, hasStat: boolean): EmbedDiffLine[] | undefined {
  switch (patch.kind) {
    case "create":
      return patch.content.split("\n").map((text) => ({ kind: "add", text }));
    case "delete":
      return patch.content.split("\n").map((text) => ({ kind: "remove", text }));
    case "patch":
      return patch.text.split("\n").map((text) => {
        if (text.startsWith("+") && !text.startsWith("+++")) return { kind: "add", text };
        if (text.startsWith("-") && !text.startsWith("---")) return { kind: "remove", text };
        return { kind: "equal", text };
      });
    case "replace":
      if (!hasStat) return undefined;
      return collapseUnchanged(lineDiff(patch.oldStr, patch.newStr), 2).map(({ kind, text }) => ({ kind, text }));
  }
}

interface QuestionOption {
  label: string;
  description: string | undefined;
}

function jsonText(value: unknown): string | undefined {
  return trimmed(scalarText(value));
}

function questionOption(raw: unknown): QuestionOption | undefined {
  if (isRecord(raw)) {
    const label = jsonText(raw.label) ?? jsonText(raw.value) ?? jsonText(raw.text);
    if (label === undefined) return undefined;
    return { label, description: jsonText(raw.description) ?? jsonText(raw.detail) };
  }
  const label = jsonText(raw);
  return label === undefined ? undefined : { label, description: undefined };
}

function questionsFrom(input: unknown): { header?: string; question: string; options: QuestionOption[] }[] {
  if (!isRecord(input)) return [];
  let raw: unknown[] = [];
  if (Array.isArray(input.questions)) raw = input.questions;
  else if (input.question !== undefined || input.prompt !== undefined) raw = [input];
  return raw.flatMap((entry) => {
    if (!isRecord(entry)) return [];
    const rawOptions = Array.isArray(entry.options) ? entry.options : Array.isArray(entry.choices) ? entry.choices : [];
    return [
      {
        header: jsonText(entry.header) ?? jsonText(entry.title),
        question: jsonText(entry.question) ?? jsonText(entry.prompt) ?? jsonText(entry.label) ?? "Answer required",
        options: rawOptions.flatMap((option) => questionOption(option) ?? []),
      },
    ];
  });
}

function questionRow(id: string, call: AgentEvent, hasResult: boolean): PresentedTranscriptItem {
  const questions = questionsFrom(call.tool_input_json);
  const body = questions.map((entry) => entry.question).join("\n\n");
  const row = baseRow(id, "question");
  row.title = questions[0]?.header ?? "Question";
  row.subtitle = hasResult ? "Answered" : "Waiting for your answer";
  row.body = body || "Claude is waiting for your answer.";
  row.status = hasResult ? "answered" : "waiting";
  row.calls = questions
    .flatMap((entry) => entry.options)
    .map((option) => ({ title: option.label, subtitle: option.description ?? "", status: "option" }));
  return row;
}

function presentationCalls(
  presentation: AgentToolPresentation | null | undefined,
  call: AgentEvent,
  result: AgentEvent | null,
  toolName: string,
): ToolCall[] {
  const calls: ToolCall[] = (presentation?.children ?? []).map((child) => {
    const entry: ToolCall = { title: child.label, subtitle: child.tool_name, status: "parsed" };
    setIf(entry, "input", prettyJsonValue(child.tool_input_json));
    if (presentation?.wrapper_recedes) setIf(entry, "output", truncatedOutput(result));
    return entry;
  });
  if (presentation?.wrapper_recedes) {
    const raw: ToolCall = {
      title: `Raw enclosing ${presentation.source_tool_name || toolName}`,
      subtitle: "Provider evidence",
      status: "raw",
    };
    setIf(raw, "rawInput", prettyJsonValue(call.tool_input_json));
    calls.push(raw);
  }
  return calls;
}

function toolRow(
  id: string,
  interaction: ToolInteraction,
  serverUrl: string | null | undefined,
): PresentedTranscriptItem {
  const orphan = interaction.pairing === "orphan";
  const result = interaction.resultEvent;
  const call = (interaction.callEvent ?? result) as AgentEvent;
  const toolName = call.tool_name ?? "Tool";
  if (toolName === "AskUserQuestion") return questionRow(id, call, result !== null);

  const presentation = call.tool_presentation;
  const resolved = resolveToolInfo(presentedToolName(call));
  const failed = isToolInteractionFailed(interaction);
  const exitCode = getToolExitCode(interaction);
  const state = call.tool_call_state;
  let status: string | undefined;
  if (orphan) status = "orphan";
  else if (state === "running") status = "running";
  else if (state === "dropped") status = "dropped";
  else if (failed) status = exitCode != null && exitCode !== 0 ? `exit ${exitCode}` : "failed";
  else if (state === "completed") status = "done";

  const editStat = isEditInteraction(interaction) ? getEditStat(interaction) : null;
  const editLabel = editStat ? formatEditStat(editStat) : null;
  const spawned = interaction.children ?? [];
  const intent = getToolIntentLabel(interaction);
  // An orphan result has no call to summarize; its output is the whole row.
  const summary = orphan ? "" : getToolSummary(interaction);

  const row = baseRow(id, "tool");
  row.title = presentation?.label ?? resolved.label;
  row.subtitle = editLabel ?? summary;
  if (status !== undefined) row.status = status;
  setIf(row, "duration", result ? toolDuration(call, result) : undefined);
  row.input =
    prettyJsonValue(presentation?.wrapper_recedes ? presentation.tool_input_json : call.tool_input_json) ?? "";
  setIf(row, "output", truncatedOutput(result ?? (state === "running" ? call : null)));
  row.calls = presentationCalls(presentation, call, result, toolName);
  if (presentation?.disposition === "parsed") {
    row.origin = `Parsed via ${presentation.execution_method || presentation.source_tool_name || toolName}`;
  }
  const refs = [...(call.media_refs ?? []), ...(result?.media_refs ?? [])];
  setIf(row, "media", mediaRefs(refs, serverUrl));
  setIf(row, "failurePreview", getFailurePreview(interaction));
  if (editStat?.patch) setIf(row, "diff", diffRows(editStat.patch, editStat.hasStat));
  setIf(row, "subagents", flattenedSubagents(spawned));
  if (spawned.length > 0) row.subagentSummary = summarizeSubagents(spawned);
  setIf(row, "toolIntent", intent);
  if (isChecklistWriteInteraction(interaction)) row.plan = true;
  if (state === "running") setIf(row, "startedAtMs", parseMs(call.timestamp));
  return row;
}

function activityRow(
  id: string,
  group: ActivityGroup,
  serverUrl: string | null | undefined,
  liteBodies?: LiteBodyState,
): PresentedTranscriptItem {
  const calls = group.interactions;
  const summary = formatActivitySummary(calls);
  const seen = new Set<string>();
  const spawned = calls.flatMap((interaction) => interaction.children ?? []).filter((child) => {
    if (seen.has(child.session_id)) return false;
    seen.add(child.session_id);
    return true;
  });

  const childCalls: ToolCall[] = calls.map((interaction) => {
    const call = (interaction.callEvent ?? interaction.resultEvent) as AgentEvent;
    const result = interaction.resultEvent;
    const presentation = call.tool_presentation;
    const state = call.tool_call_state;
    const editStat = isEditInteraction(interaction) ? getEditStat(interaction) : null;
    const editLabel = editStat ? formatEditStat(editStat) : null;
    const summaryLine = editLabel ?? getToolSummary(interaction);
    const entry: ToolCall = {
      id: interaction.callEvent ? `tool:${interaction.callEvent.id}` : `orphan:${interaction.resultEvent?.id}`,
      title: presentation?.label ?? resolveToolInfo(presentedToolName(call)).label,
      subtitle: summaryLine,
      status:
        state === "running" ? "running" : state === "dropped" ? "dropped" : state === "failed" ? "failed" : "done",
    };
    setIf(entry, "duration", result ? toolDuration(call, result) : undefined);
    entry.input =
      prettyJsonValue(presentation?.wrapper_recedes ? presentation.tool_input_json : call.tool_input_json) ??
      "";
    if (presentation?.wrapper_recedes) setIf(entry, "rawInput", prettyJsonValue(call.tool_input_json));
    setIf(entry, "output", truncatedOutput(result ?? (state === "running" ? call : null)));
    setIf(entry, "media", mediaRefs([...(call.media_refs ?? []), ...(result?.media_refs ?? [])], serverUrl));
    if (editStat?.patch) setIf(entry, "diff", diffRows(editStat.patch, editStat.hasStat));
    setIf(entry, "atMs", parseMs(call.timestamp));
    if (state === "running") setIf(entry, "startedAtMs", entry.atMs);
    const intent = trimmed(call.tool_intent);
    if (intent !== summaryLine) setIf(entry, "toolIntent", intent);
    const cursors = bodyCursors([interaction]);
    if (cursors.length > 0) {
      entry.bodyCursors = cursors;
      entry.bodyState = bodyState(cursors, liteBodies);
    }
    return entry;
  });

  const row = baseRow(id, "activityGroup");
  row.title = summary || "Activity";
  row.subtitle = String(calls.length);
  row.calls = childCalls;
  setIf(row, "subagents", flattenedSubagents(spawned));
  if (spawned.length > 0) row.subagentSummary = summarizeSubagents(spawned);
  return row;
}

// -- Row mapping --------------------------------------------------------------

function rowId(item: TimelineItem): string | null {
  switch (item.kind) {
    case "seam":
      return item.seam.key;
    case "action":
      return item.action.action.id;
    case "compaction":
      return `compaction-boundary:${item.event.id}`;
    case "provider_notification":
      return `provider-notification:${item.event.id}`;
    case "reasoning":
      return `reasoning:${item.event.id}`;
    case "message":
      return `${item.event.role === "user" ? "user" : "prose"}:${item.event.id}`;
    case "tool":
      return item.interaction.callEvent
        ? `tool:${item.interaction.callEvent.id}`
        : `orphan:${item.interaction.resultEvent?.id}`;
    case "activity_group": {
      const first = item.group.interactions[0];
      return `activity:${first?.callEvent?.id ?? "missing"}`;
    }
  }
}

function mapItem(
  item: TimelineItem,
  id: string,
  input: PresentTranscriptInput,
  clock: ClockOptions,
  goalEnds: ReadonlyMap<string, GoalEndPresentation>,
): PresentedTranscriptItem | null {
  const { serverUrl, liteBodies, provider } = input;
  let row: PresentedTranscriptItem;
  switch (item.kind) {
    case "seam": {
      row = baseRow(id, "seam");
      row.title = item.seam.label;
      setIf(row, "subtitle", item.seam.description);
      return row;
    }
    case "action": {
      row = baseRow(id, "action");
      row.title = item.action.label;
      setIf(row, "subtitle", item.action.action.provider);
      row.status = item.action.action.kind;
      return row;
    }
    case "compaction": {
      row = baseRow(id, "compaction");
      const compaction = describeCompaction(item.event, item.parts);
      row.title = compaction.title;
      setIf(row, "subtitle", compaction.detail);
      setIf(row, "body", compaction.summary);
      return row;
    }
    case "provider_notification": {
      row = notificationRow(id, item.event.content_text ?? "", { event: item.event });
      if (item.stream) row.taskStream = taskStreamRow(item.stream, clock);
      const members = item.stream && item.stream.length > 0 ? item.stream : [item.event];
      if (members.every((member) => isRoutineStopNotice(member.task_notification as Record<string, unknown> | null | undefined))) {
        row.routineNotices = members.map((member) => member.content_text ?? "");
      }
      return row;
    }
    case "reasoning": {
      const text = item.event.content_text ?? "";
      row = baseRow(id, "reasoning");
      row.body = stripLegacyReasoningPrefix(text);
      if (item.event.reasoning_withheld || item.event.item?.visibility === "withheld") row.reasoningWithheld = true;
      return row;
    }
    case "message": {
      const event = item.event;
      const origin: string | null | undefined = event.input_origin?.origin;
      if (event.role === "user" && (origin === "wake" || origin === "longhouse")) {
        row = notificationRow(id, event.content_text ?? "Background task finished", {
          origin,
          wake: origin === "wake",
        });
      } else {
        row = messageRow(
          id,
          event.role === "user" ? "user" : "assistant",
          event,
          serverUrl,
          provider,
          goalEnds.get(String(event.id)) ?? null,
        );
      }
      break;
    }
    case "tool": {
      const interaction = mergedInteraction(item.interaction, liteBodies);
      row = toolRow(id, interaction, serverUrl);
      attachCursors(row, [interaction], liteBodies);
      break;
    }
    case "activity_group": {
      const merged: ActivityGroup = {
        ...item.group,
        interactions: item.group.interactions.map((interaction) => mergedInteraction(interaction, liteBodies)),
      };
      row = activityRow(id, merged, serverUrl, liteBodies);
      attachCursors(row, merged.interactions, liteBodies);
      break;
    }
  }
  const turnEnd = turnEndFor(item, clock);
  if (turnEnd) row.turnEnd = turnEnd;
  return row;
}

function attachCursors(
  row: PresentedTranscriptItem,
  interactions: readonly ToolInteraction[],
  lite: LiteBodyState | undefined,
): void {
  const cursors = bodyCursors(interactions);
  if (cursors.length === 0) return;
  row.bodyCursors = cursors;
  row.bodyState = bodyState(cursors, lite);
}

export interface PresentedTranscriptWithTimes {
  items: PresentedTranscriptItem[];
  /** Newest saved event timestamp (ms) per row id; live preview rows are omitted. */
  rowTimes: Map<string, number>;
}

/**
 * Consecutive background completions (wake notices only) read as one row with
 * a count, placed at the latest one. Longhouse's own close and cleanup
 * notices are never merged, and a message between two completions keeps them
 * apart.
 */
export function collapsingProviderNotifications(
  rows: PresentedTranscriptItem[],
  rowTimes?: Map<string, number>,
): PresentedTranscriptItem[] {
  const out: PresentedTranscriptItem[] = [];
  let run: PresentedTranscriptItem[] = [];
  const flush = () => {
    const latest = run[run.length - 1];
    if (!latest) return;
    if (run.length === 1) {
      out.push(latest);
    } else {
      const merged = notificationRow(latest.id, `${latest.body ?? "Background task finished"} (${run.length} updates)`, {
        wake: true,
      });
      if (latest.turnEnd) merged.turnEnd = latest.turnEnd;
      setIf(merged, "atMs", latest.atMs);
      if (rowTimes) {
        let maxTime: number | null = null;
        for (const entry of run) {
          const t = rowTimes.get(entry.id);
          if (t !== undefined && (maxTime === null || t > maxTime)) maxTime = t;
          rowTimes.delete(entry.id);
        }
        if (maxTime !== null) rowTimes.set(merged.id, maxTime);
      }
      out.push(merged);
    }
    run = [];
  };
  for (const row of rows) {
    if (row.wake === true) {
      run.push(row);
    } else {
      flush();
      out.push(row);
    }
  }
  flush();
  return out;
}

function sortMs(item: TimelineItem): number | null {
  let timestamp: string | undefined;
  switch (item.kind) {
    case "seam":
      timestamp = item.seam.timestamp;
      break;
    case "action":
      timestamp = item.action.timestamp;
      break;
    case "tool":
      timestamp = (item.interaction.callEvent ?? item.interaction.resultEvent)?.timestamp;
      break;
    case "activity_group":
      timestamp = (item.group.interactions[0]?.callEvent ?? item.group.interactions[0]?.resultEvent)?.timestamp;
      break;
    default:
      timestamp = item.event.timestamp;
  }
  return parseMs(timestamp) ?? null;
}

interface PresentedRow {
  row: PresentedTranscriptItem;
  live: boolean;
  liveMs: number;
  /** The timeline item this row draws (its index in the model's items). */
  at: number;
}

/**
 * Where the server put each overlay row's input. Anchored: the timeline index
 * it goes before (`anchoredIndex`, as on the web). Tail: below every row,
 * live ones included. An overlay row with neither (the server has no row
 * for it, or the loaded pages lack it) is not here.
 */
interface OverlayPlacement {
  anchored: Map<OverlayRow, { at: number; order: number }>;
  tail: Set<OverlayRow>;
}

function overlayPlacement(
  overlay: OverlayRow[],
  split: SplitProjection,
  items: readonly TimelineItem[],
): OverlayPlacement {
  const placement: OverlayPlacement = { anchored: new Map(), tail: new Set() };
  if (!overlay.some((entry) => entry.inputId)) return placement;
  let livePreviewStart = items.length;
  while (livePreviewStart > 0 && isLivePreviewTimelineItem(items[livePreviewStart - 1])) livePreviewStart -= 1;
  const rows = new Map<string, { placement: "anchored" | "tail"; after: number; order: number }>();
  split.inputRows.forEach((row, order) => {
    rows.set(inputItemIdentity(row.input), { placement: row.placement, after: row.after, order });
  });
  for (const entry of overlay) {
    const row = entry.inputId ? rows.get(entry.inputId) : undefined;
    if (!row) continue;
    if (row.placement === "tail") placement.tail.add(entry);
    else placement.anchored.set(entry, { at: anchoredIndex(row.after, items, livePreviewStart, split.order), order: row.order });
  }
  return placement;
}

/**
 * Rows native owns, merged in: one the server placed stands where its input
 * row stands, and one it keeps at the tail (queued, failed, a steer still
 * waiting) stays below every row, as on the web. A send the server has no
 * row for yet waits at the tail too, above the live reply that may be
 * answering it, unless it is a steer: the agent has not read one yet.
 */
function placeOverlay(rows: PresentedRow[], overlay: OverlayRow[], where: OverlayPlacement): PresentedTranscriptItem[] {
  const { anchored, tail } = where;
  const placed = overlay
    .filter((entry) => anchored.has(entry))
    .sort((a, b) => {
      const x = anchored.get(a)!;
      const y = anchored.get(b)!;
      return x.at - y.at || x.order - y.order;
    });
  let remaining = overlay.filter((entry) => !anchored.has(entry) && !tail.has(entry));
  const out: PresentedTranscriptItem[] = [];
  for (const { row, live, liveMs, at } of rows) {
    while (placed.length > 0 && anchored.get(placed[0])!.at <= at) {
      out.push(placed.shift()!.row);
    }
    if (live) {
      const insertion = remaining.filter((entry) => {
        if (entry.row.status?.split(" ").includes("waitingForAgent")) return false;
        switch (entry.phase) {
          case "submitting":
          case "working":
          case "sent":
            return true;
          case "queued":
            return entry.createdAtMs <= liveMs;
          default:
            return false;
        }
      });
      if (insertion.length > 0) {
        out.push(...insertion.map((entry) => entry.row));
        remaining = remaining.filter((entry) => !insertion.includes(entry));
      }
    }
    out.push(row);
  }
  out.push(
    ...placed.map((entry) => entry.row),
    ...remaining.map((entry) => entry.row),
    ...overlay.filter((entry) => tail.has(entry)).map((entry) => entry.row),
  );
  return out;
}

/** The line that closes an open session's transcript (`liveStep.ts`), as a row. */
function liveRow(
  current: LiveStep | null,
  provider: string | null | undefined,
  lastMs: number | null,
  agents: { working: number; back: number },
): PresentedTranscriptItem {
  const row = baseRow(LIVE_LINE_ID, "live");
  const step = liveStepBesideAgents(current, agents.working);
  if (!step) {
    row.live = { step: "rest", key: "rest", text: "", sinceMs: lastMs, calls: [] };
    return row;
  }
  if (!current) {
    // The agent itself rests: a message sent now starts its work, so the step stays "rest".
    row.live = { step: "rest", key: "agents", text: step.label ?? "", calls: [] };
    return row;
  }
  const [first] = step.calls;
  const { command, name, text } = first ? callText(first) : { command: null, name: null, text: step.label };
  const isAboutAgents = step.kind === "background" && !first && (agents.working > 0 || step.label === AGENTS_BACK);
  const said = text ? [name, text].filter(Boolean).join(" ") : null;
  row.live = {
    step: step.kind,
    key: `${step.kind}:${first?.key ?? ""}`,
    text: said ?? command ?? (step.kind === "writing" ? "Writing" : "Thinking"),
    // A phone's line has room for one: what the step is for, else the command.
    isCommand: said === null && command !== null,
    note: step.calls.length > 1 ? `+${step.calls.length - 1} more`
      : isAboutAgents ? (agents.working > 0 && agents.back > 0 ? `${agents.back} back` : null)
      : step.kind === "background" ? "in background" : null,
    sinceMs: step.sinceMs,
    timeoutSeconds: step.kind === "tool" ? declaredTimeoutSeconds(first, provider ?? null) : null,
    calls: step.calls.map((call) => {
      const line = callText(call);
      return { text: line.text, target: getToolTargetText(call), isCommand: line.command !== null, output: liveOutput(call, LIVE_OUTPUT_LINES) };
    }),
  };
  return row;
}

/** A send made while the agent works waits under the line; every other row stands above it. */
function withLiveRow(items: PresentedTranscriptItem[], live: PresentedTranscriptItem, below: ReadonlySet<string> | undefined) {
  let index = items.length;
  while (index > 0 && below?.has(items[index - 1].id)) index -= 1;
  return [...items.slice(0, index), live, ...items.slice(index)];
}

/** When a row says it happened: the provider's own stamp where a message has one, as on the web. */
function shownMs(item: TimelineItem): number | null {
  const providerTime = item.kind === "message" ? item.event.item?.provider_time : null;
  return parseMs(providerTime ?? undefined) ?? sortMs(item);
}

function isLiveAssistantRow(item: TimelineItem): boolean {
  return item.kind === "message" && item.event.role !== "user" && isLivePreviewEvent(item.event);
}

/** Served projection items and native overlay rows to the embed's rows plus saved row timestamps. */
export function presentTranscriptWithTimes(input: PresentTranscriptInput): PresentedTranscriptWithTimes {
  // Input rows (`inputs=rows`) say where overlay rows stand; the timeline
  // model draws only the transcript rows.
  const split = splitInputRows(input.items);
  const model = buildTimelineModel(withLiteBodies(split.items, input.liteBodies), input.subagents ?? []);
  const trail = narrationTrail(model.items);
  const clock: ClockOptions = { now: input.now ?? new Date(), locale: input.locale, timeZone: input.timeZone, hourCycle: input.hourCycle };
  const goalEnds = new Map<string, GoalEndPresentation>();
  {
    let activeStartMs: number | null = null;
    let activeTurns = 0;
    for (const item of model.items) {
      if (item.kind !== "message") continue;
      const ev = item.event;
      if (ev.role === "user") {
        const isConfirmedGoal =
          ev.item?.command?.name === "goal" && ev.item.command.recognized !== false;
        const parsed = ev.content_text ? classifyOwnerText(ev.content_text) : null;
        if (isConfirmedGoal || (ev.item?.command == null && parsed?.kind === "command" && parsed.name === "goal")) {
          activeStartMs = parseMs(ev.item?.provider_time ?? ev.timestamp) ?? null;
          activeTurns = 0;
        }
      } else if (ev.role === "assistant" && ev.item?.goal_end) {
        activeTurns += 1;
        const endMs = parseMs(ev.timestamp);
        const durationSeconds =
          activeStartMs !== null && endMs !== undefined && endMs >= activeStartMs
            ? Math.round((endMs - activeStartMs) / 1000)
            : null;
        const duration = durationSeconds && durationSeconds > 0 ? formatGoalDuration(durationSeconds) : null;
        const turns = activeStartMs !== null && activeTurns > 0
          ? `${activeTurns} ${activeTurns === 1 ? "turn" : "turns"}`
          : null;
        const outcome = ev.item.goal_end;
        let text: string;
        if (outcome === "complete") {
          if (duration && turns) text = `Goal complete · ran ${duration} over ${turns}`;
          else if (duration) text = `Goal complete · ran ${duration}`;
          else if (turns) text = `Goal complete · ${turns}`;
          else text = "Goal complete";
        } else {
          text = duration ? `Goal cancelled after ${duration}` : "Goal cancelled";
        }
        goalEnds.set(String(ev.id), { outcome, text });
        activeStartMs = null;
        activeTurns = 0;
      } else if (ev.role === "assistant" && activeStartMs !== null) {
        activeTurns += 1;
      }
    }
  }
  const rows: PresentedRow[] = [];
  const rowTimes = new Map<string, number>();
  const step = input.work ? liveStep(model.items, input.work) : null;
  const onLine: ReadonlySet<ToolInteraction> = new Set(step?.kind === "tool" ? step.calls : []);
  const inBackground = input.work ? backgroundRunningCalls(model.items, input.work.delegation) : null;
  model.items.forEach((item, at) => {
    if (item.kind === "tool" && onLine.has(item.interaction)) return;
    const id = rowId(item);
    if (id === null) return;
    const row = mapItem(item, id, input, clock, goalEnds);
    if (!row) return;
    setIf(row, "atMs", shownMs(item));
    if (trail.has(timelineItemIdentity(item))) row.narrationTrail = true;
    const calls = item.kind === "tool" ? [item.interaction] : item.kind === "activity_group" ? item.group.interactions : [];
    calls.forEach((call, index) => {
      if (!inBackground?.has(call.key)) return;
      const entry = item.kind === "tool" ? row : row.calls?.[index];
      if (!entry) return;
      entry.status = "still running";
      delete entry.duration;
    });
    if (!isLivePreviewTimelineItem(item)) {
      const time = timelineItemTime(item);
      if (time !== null) rowTimes.set(row.id, time);
    }
    rows.push({ row, live: isLiveAssistantRow(item), liveMs: sortMs(item) ?? Number.NEGATIVE_INFINITY, at });
  });
  const overlay = (input.overlay ?? []).map((entry) => ({ ...entry, row: { ...entry.row, atMs: entry.createdAtMs } }));
  const where = overlay.length ? overlayPlacement(overlay, split, model.items) : null;
  let placed = where ? placeOverlay(rows, overlay, where) : rows.map((entry) => entry.row);
  // An empty transcript keeps its own message.
  if (input.work && placed.length + onLine.size > 0) {
    const lastMs = newestTime([...rowTimes.values(), ...overlay.map((entry) => entry.createdAtMs)]);
    placed = withLiveRow(placed, liveRow(step, input.provider, lastMs, {
      working: (input.agents ?? []).filter(isActiveWorker).length,
      back: (input.agents ?? []).filter((agent) => agent.status === "done" && isBackThisTurn(agent, input.work?.turnStartMs ?? null)).length,
    }), input.belowLine);
  }
  return { items: collapsingProviderNotifications(placed, rowTimes), rowTimes };
}

/** Served projection items and native overlay rows to the embed's rows. */
export function presentTranscript(input: PresentTranscriptInput): PresentedTranscriptItem[] {
  return presentTranscriptWithTimes(input).items;
}
