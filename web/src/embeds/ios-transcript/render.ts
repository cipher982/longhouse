import { itemReconcilerKeys, keyForNode, nodeForKey, reconcile, resetReconciler } from "./reconcile";
import { markdownToHtml } from "./markdown";
import { attachCopyHandlers, attachSubmittedInputHandlers } from "./rows";
import {
  captureAnchor,
  distanceFromBottom,
  isStickingToBottom,
  readingRow,
  resetScrollForTesting,
  retargetAnchor,
  setStickToBottom,
  settle,
  showRowAt,
} from "./scroll";
import { stampTimes, type ReaderClock } from "./rowTimes";
import { parkSideScrollers } from "./sideScrollers";
import { stackSteps, type StepLayout } from "./stackSteps";
import { holdLive, unsavedLive, withLive, withLiveOutput } from "../../shared/session/model/liveItems";
import { isLivePreviewEvent } from "../../shared/session/model/timelineModel";
import type { AgentSessionProjectionItem } from "../../shared/api/agents";
import { parseUTC } from "../../shared/lib/dateUtils";
import type { LiveStepState } from "../../shared/session/model/liveStep";
import { presentTranscriptWithTimes } from "../../shared/session/model/presentTranscript";
import { heldSpace, tailLayout, type TailLayout } from "../../shared/transcript/heldSpace";
import {
  isSessionRunningState,
  newestTime,
  parseReadingMemory,
  resolveReturnPlacement,
  RETURN_WINDOW_MS,
  type ReadingMemory,
  type ReadingRow,
  type ReturnContext,
} from "../../shared/session/model/readingMemory";
import { agentList, attachAgentHandlers, resetAgents, settleAgents } from "./agents";
import { attachSubagentHandlers } from "./subagents";
import { hasEnded, normalizeAgentStatus } from "../../shared/session/model/agentWave";
import { attachToolBodyHandlers } from "./liteBodies";
import { updateRunningTimers } from "./toolCards";
import type { FrameMetrics, RenderMetrics, TranscriptItem, TranscriptPayload, TranscriptProjection } from "./types";

const RETURN_STICK_THRESHOLD = 24;

let currentItems: TranscriptItem[] = [];
/// What the rows were last built from.
let lastDrawn: TranscriptProjection | null = null;
let lastError: string | null = null;
/// Sends made while the agent worked, by row id: they wait under the live line.
/// Decided at first sight, so a receipt that changes state never moves one across it.
let sendSides = new Map<string, boolean>();
let heldLive: { sessionId: string; held: ReturnType<typeof holdLive> } | null = null;
let stepLayout: StepLayout | null = null;
let activeSessionKey: string | null = null;
/// `placed`: the page moved to where the reader left, on cached rows. Until the
/// fresh rows are drawn, a message they sent since can still move it there.
let returnState: { memory: ReadingMemory | null; initialUnread: boolean; isRunning: boolean; settled: boolean; placed: boolean; until: number } | null = null;
let returnExpiryTimer: ReturnType<typeof setTimeout> | null = null;
let hasAppliedColdUnread = false;
let currentRowTimes: ReadonlyMap<string, number> = new Map();
let latestSavedRowTime: number | null = null;
let seenThrough: number | null = null;
const transcriptFrames = new Map<number, Promise<FrameMetrics>>();
let runningTimerHandle: ReturnType<typeof setInterval> | null = null;

function clearReturnExpiryTimer(): void {
  if (returnExpiryTimer !== null) {
    clearTimeout(returnExpiryTimer);
    returnExpiryTimer = null;
  }
}

const isAwaitingPlacement = () => returnState !== null && !returnState.placed;
const isAwaitingRestore = () => isAwaitingPlacement() && returnState?.memory?.atBottom === false;

function finalizeReturnWithoutPlacement(): void {
  const wasAwaitingRestore = isAwaitingRestore();
  returnState = null;
  clearReturnExpiryTimer();
  if (wasAwaitingRestore && !isStickingToBottom()) {
    setStickToBottom(true);
    settle("layout");
  }
}

function scheduleReturnExpiry(): void {
  clearReturnExpiryTimer();
  if (!returnState) return;
  const remaining = Math.max(0, returnState.until - Date.now());
  returnExpiryTimer = setTimeout(() => {
    returnExpiryTimer = null;
    if (!returnState) return;
    finalizeReturnWithoutPlacement();
  }, remaining);
}

function resolveContextIsRunning(returnContext?: ReturnContext | null): boolean {
  if (!returnContext) return false;
  if (returnContext.activityState !== undefined || returnContext.activeCallCount !== undefined) {
    return isSessionRunningState(returnContext.activityState, returnContext.activeCallCount);
  }
  return Boolean(returnContext.isRunning);
}

function syncRunningTimerInterval(root: ParentNode): void {
  const count = updateRunningTimers(root);
  if (count > 0 && runningTimerHandle === null) {
    runningTimerHandle = setInterval(() => {
      const container = document.getElementById("root");
      if (!container || updateRunningTimers(container) === 0) {
        if (runningTimerHandle !== null) {
          clearInterval(runningTimerHandle);
          runningTimerHandle = null;
        }
      }
      // An agent at work blinks with its clock, not in an animation that never lets the phone idle.
      document.documentElement.toggleAttribute("data-dim");
    }, 1000);
  } else if (count === 0 && runningTimerHandle !== null) {
    clearInterval(runningTimerHandle);
    runningTimerHandle = null;
  }
}

/// Test seam: a fresh document state, as after a document load.
export function resetTranscriptStateForTesting(): void {
  currentItems = [];
  heldLive = null;
  sendSides = new Map();
  stepLayout = null;
  activeSessionKey = null;
  returnState = null;
  clearReturnExpiryTimer();
  hasAppliedColdUnread = false;
  currentRowTimes = new Map();
  latestSavedRowTime = null;
  seenThrough = null;
  transcriptFrames.clear();
  if (runningTimerHandle !== null) {
    clearInterval(runningTimerHandle);
    runningTimerHandle = null;
  }
  lastDrawn = null;
  resetAgents();
  resetReconciler();
  resetScrollForTesting();
}

/// `window.waitForTranscriptFrame`: resolves once the frame a render queued
/// has painted, with its timings.
export async function waitForTranscriptFrame(sequence: number): Promise<FrameMetrics> {
  const frame = transcriptFrames.get(sequence);
  if (!frame) throw new Error(`missing transcript frame ${sequence}`);
  const metrics = await frame;
  transcriptFrames.delete(sequence);
  return metrics;
}

export function decodePayload(base64: string): TranscriptPayload {
  const binary = atob(base64);
  const bytes = Uint8Array.from(binary, (character) => character.charCodeAt(0));
  return JSON.parse(new TextDecoder().decode(bytes));
}

/// Native appends the live preview to the saved rows as one event: a reply, a
/// call, or the result of a call that just ended. It is held until its saved
/// row is drawn, by the same rules as the web page.
function withHeldLive({ items, provider, atRest }: TranscriptProjection): AgentSessionProjectionItem[] {
  const saved = items.filter((item) => !isLivePreviewEvent(item.event));
  const sessionId = items[items.length - 1]?.session_id ?? "";
  const before = heldLive?.sessionId === sessionId ? heldLive.held : [];
  const event = items.find((item) => isLivePreviewEvent(item.event))?.event;
  // A result names no arguments, so on its own it is no row; it ends the call held from before.
  const isDrawable = event?.role === "assistant" || before.some((item) => item.tool_call_id === event?.tool_call_id);
  const preview: Parameters<typeof holdLive>[1] =
    event && isDrawable
      ? {
          event_id: Number(/\d+/.exec(String(event.id))?.[0] ?? 0),
          text: event.content_text ?? "",
          role: "assistant",
          event_origin: "live_provisional",
          timestamp: event.timestamp,
          is_provisional: true,
          is_complete: false,
          is_stale: false,
          tool_name: event.tool_name ?? null,
          tool_input_json: event.tool_input_json as Record<string, unknown> | null,
          tool_call_id: event.tool_call_id ?? null,
          tool_call_state: event.tool_call_state ?? null,
          tool_output_text: event.tool_output_text ?? null,
          tool_intent: event.tool_intent ?? null,
          tool_intent_source: event.tool_intent_source ?? null,
          tool_target: event.tool_target ?? null,
        }
      : null;
  const held = unsavedLive(holdLive(before, preview), saved, provider);
  heldLive = { sessionId, held };
  // The stream runs ahead of the state read, so a live event outranks a resting state.
  const stoppedAt = atRest && !event ? Number.POSITIVE_INFINITY : 0;
  return withLiveOutput(withLive(saved, held, sessionId, { provider, stoppedAt }), preview);
}

function liveState({ work }: TranscriptProjection): LiveStepState | null {
  if (!work) return null;
  const time = (stamp: string | null | undefined) => (stamp ? parseUTC(stamp).getTime() || null : null);
  return {
    working: work.working,
    waiting: work.waiting,
    // Native says at rest only once it knows, so a live row always outranks it (as in withHeldLive).
    observedAtMs: null,
    turnStartMs: time(work.turnStartedAt),
    agentsBack: new Set((work.agents ?? []).flatMap((agent) => (hasEnded(agent.status) && agent.nativeId ? [agent.nativeId] : []))),
    thinkingLabel: work.thinkingLabel,
    delegation: {
      state: work.registryObservedAt ? (work.tasks?.length ? "pending" : "none") : "unknown",
      observed_at: work.registryObservedAt,
      items: (work.tasks ?? []).map((task) => ({ id: task.id, kind: "task", status: task.status, description: task.description, started_at: task.startedAt })),
    } as LiveStepState["delegation"],
  };
}

function sendsBelowLine({ overlay, work }: TranscriptProjection): Set<string> {
  const shown = currentItems.find((item) => item.kind === "live")?.live?.step;
  const isBusy = shown ? shown !== "rest" : Boolean(work?.working || work?.waiting);
  for (const { row } of overlay ?? []) if (!sendSides.has(row.id)) sendSides.set(row.id, isBusy);
  return new Set([...sendSides].flatMap(([id, below]) => (below ? [id] : [])));
}

function readerClock({ timeZone, hourCycle }: TranscriptProjection): ReaderClock {
  // A fixed-offset Foundation identifier may be unknown to WebKit.
  try { new Intl.DateTimeFormat(undefined, { timeZone }); } catch { return { hourCycle }; }
  return { timeZone, hourCycle };
}

/// Native sends served events and its own state; the shared model builds the
/// rows, so this document and the web timeline cannot disagree.
function presentProjection(sent: TranscriptProjection, clock: ReaderClock): { items: TranscriptItem[]; rowTimes: Map<string, number> } {
  const projection = withAgentStatuses(sent);
  const lite = projection.liteBodies;
  const presented = presentTranscriptWithTimes({
    ...clock,
    items: withHeldLive(projection),
    subagents: projection.subagents,
    serverUrl: projection.serverUrl ? "lh-media://server" : undefined,
    provider: projection.provider,
    overlay: projection.overlay,
    work: liveState(projection),
    agents: projection.work?.agents,
    belowLine: sendsBelowLine(projection),
    liteBodies: lite
      ? {
          bodies: new Map((lite.bodies ?? []).map((body) => [body.cursor, body])),
          loading: new Set(lite.loading ?? []),
          failed: new Set(lite.failed ?? []),
          unavailable: new Set(lite.unavailable ?? []),
        }
      : undefined,
  });
  lastDrawn = projection;
  return { ...presented, items: withAgentList(presented.items, projection) };
}

/// Native's roster names a status in its own words.
function withAgentStatuses(projection: TranscriptProjection): TranscriptProjection {
  const { work } = projection;
  if (!work?.agents) return projection;
  return { ...projection, work: { ...work, agents: work.agents.map((agent) => ({ ...agent, status: normalizeAgentStatus(agent.status) })) } };
}

/// The live row with the agents under it as they are now.
function withAgentList(items: readonly TranscriptItem[], projection: TranscriptProjection): TranscriptItem[] {
  return items.map((item) => (item.live ? { ...item, live: { ...item.live, agents: agentList(item.live, projection) ?? undefined } } : item));
}

/// Puts `items` on the page and gives each part of its end the room it had.
function draw(root: HTMLElement, items: TranscriptItem[], errorMessage: string | null | undefined, isAfresh: boolean): ReturnType<typeof reconcile> {
  currentItems = items;
  lastError = errorMessage ?? null;
  const tail = isAfresh ? null : drawnTail(root);
  const result = reconcile(root, currentItems, errorMessage, attachExpandHandlers);
  const emptied = settleAgents(root, parseFloat(liveLineIn(root)?.style.marginTop ?? "") || 0);
  holdTail(root, tail, result.replaced, emptied);
  syncRunningTimerInterval(root);
  retargetAnchor(result.replaced);
  settle("render");
  return result;
}

/// The reader asked for every agent: the list as it is, with all of its rows.
function redrawAgents(): void {
  const root = document.getElementById("root");
  if (!root || !lastDrawn) return;
  if (!isStickingToBottom()) captureAnchor();
  draw(root, withAgentList(currentItems, lastDrawn), lastError, false);
}

function messageText(id: string): string | null {
  const item = currentItems.find((row) => row.id === id && (row.kind === "message" || row.kind === "submitted"));
  return item ? (item.fullBody ?? item.body ?? null) : null;
}

function attachExpandHandlers(scope: ParentNode = document): void {
  parkSideScrollers(scope);
  attachCopyHandlers(scope, messageText);
  attachSubagentHandlers(scope);
  attachAgentHandlers(scope, redrawAgents);
  attachSubmittedInputHandlers(scope);
  attachToolBodyHandlers(scope);
  for (const button of scope.querySelectorAll("[data-expand-index]")) {
    button.addEventListener("click", () => {
      const index = Number(button.getAttribute("data-expand-index"));
      const item = currentItems[index];
      if (!item || !item.fullBody) return;
      const article = button.closest("[data-message-index]");
      if (article) {
        const content = article.querySelector(".message-content")!;
        content.innerHTML = markdownToHtml(item.fullBody);
      } else {
        const bubble = button.parentElement!.querySelector(".bubble")!;
        bubble.textContent = item.fullBody;
      }
      button.remove();
    });
  }
}

const liveLineIn = (root: HTMLElement) => root.querySelector<HTMLElement>(":scope > .live");

function drawnTail(root: HTMLElement): TailLayout {
  const line = liveLineIn(root);
  return tailLayout(root, line, parseFloat(line?.style.marginTop ?? "") || 0);
}

/// Keeps what an update would push down where it was, as the web page does
/// (heldSpace.ts). Only an open session has the line, and only its rows move.
function holdTail(root: HTMLElement, before: TailLayout | null, replaced: ReadonlyMap<Element, Element>, reserved: number): void {
  const line = liveLineIn(root);
  if (!line) return;
  if (!before) {
    line.style.marginTop = "";
    return;
  }
  // The line's node may be a kept one that still carries the space held before.
  const tops = new Map([...before.tops].map(([row, top]) => [replaced.get(row) ?? row, top]));
  const held = heldSpace({ ...before, tops }, tailLayout(root, line, 0), { pinned: isStickingToBottom(), view: window.innerHeight, reserved });
  line.style.marginTop = held > 0 ? `${held}px` : "";
}

export interface ReadingPlace {
  key: string;
  top: number;
}

/// `window.readingPlace`: native keeps this so a document WebKit discards
/// (a killed content process) can be reloaded where the reader was.
export function readingPlace(): ReadingPlace | null {
  const row = readingRow();
  const key = row ? keyForNode(row.node) : null;
  return row && key !== null ? { key, top: row.top } : null;
}

/// `window.disarmReturn`: native calls this when the reader drags or sends.
export function disarmReturn(): void {
  returnState = null;
  clearReturnExpiryTimer();
}

/// `window.readingMemory`: the shared reading memory contract persisted by
/// native across session switches and app restarts. Returns null while a
/// return placement is still waiting for catch-up rows so the saved place is
/// never overwritten by a partial snapshot.
export function readingMemory(): ReadingMemory | null {
  if (isAwaitingPlacement()) return null;
  if (isStickingToBottom()) {
    if (latestSavedRowTime !== null) seenThrough = latestSavedRowTime;
    return { atBottom: true, seenThrough, rowId: null, rowOffset: 0 };
  }
  const row = readingRow();
  const key = row ? keyForNode(row.node) : null;
  return { atBottom: false, seenThrough, rowId: key, rowOffset: row ? row.top : 0 };
}

function runPendingReturnPlacement(): void {
  if (!returnState) return;
  const keys = itemReconcilerKeys(currentItems);
  const placement = resolveReturnPlacement({
    memory: returnState.memory,
    expired: Date.now() > returnState.until,
    settled: returnState.settled,
    initialUnread: returnState.initialUnread,
    isRunning: returnState.isRunning,
    rows: buildReadingRows(currentItems, keys, currentRowTimes),
    measureTop: (key) => {
      const node = nodeForKey(key);
      if (!node || node.getClientRects().length === 0) return null;
      return node.getBoundingClientRect().top;
    },
    viewportHeight: window.innerHeight,
  });
  if (returnState.placed && (placement.kind !== "place" || placement.target.reason === "restore")) {
    if (returnState.settled) disarmReturn();
  } else if (placement.kind === "place") {
    const { key, gap } = placement.target;
    const targetNode = nodeForKey(key);
    if (targetNode) {
      showRowAt(targetNode, gap);
      setStickToBottom(distanceFromBottom() < RETURN_STICK_THRESHOLD);
    }
    seenThrough = latestSavedRowTime ?? seenThrough;
    if (returnState.settled) {
      disarmReturn();
    } else {
      returnState = { ...returnState, placed: true, memory: { atBottom: false, seenThrough, rowId: key, rowOffset: gap } };
      scheduleReturnExpiry();
    }
  } else if (placement.kind === "none") {
    finalizeReturnWithoutPlacement();
  } else {
    scheduleReturnExpiry();
  }
}

/// `window.applyReturnContext`: applies late server session facts (for a cold
/// unread open) against the already-rendered DOM without re-encoding rows.
export function applyReturnContext(returnContext: ReturnContext | null | undefined): {
  stick_to_bottom: boolean;
  reading_memory: ReadingMemory | null;
} {
  if (returnContext && returnState && returnContext.settled) {
    returnState.settled = true;
    runPendingReturnPlacement();
  } else if (
    returnContext &&
    !hasAppliedColdUnread &&
    !returnState &&
    returnContext.initialUnread &&
    !resolveContextIsRunning(returnContext) &&
    isStickingToBottom()
  ) {
    hasAppliedColdUnread = true;
    returnState = {
      memory: null,
      initialUnread: true,
      isRunning: false,
      settled: Boolean(returnContext.settled),
      placed: false,
      until: Date.now() + RETURN_WINDOW_MS,
    };
    runPendingReturnPlacement();
  }
  return {
    stick_to_bottom: isStickingToBottom(),
    reading_memory: readingMemory(),
  };
}

function buildReadingRows(
  items: readonly TranscriptItem[],
  keys: readonly string[],
  rowTimes: ReadonlyMap<string, number>,
): ReadingRow[] {
  return items.map((item, i) => ({
    key: keys[i],
    isPrompt: item.kind === "message" && item.role === "user",
    isReply:
      item.kind === "message" &&
      item.role === "assistant" &&
      !item.apiError &&
      (Boolean(item.body?.trim()) || (item.media?.length ?? 0) > 0),
    phase: item.phase ?? null,
    timestampMs: rowTimes.get(item.id) ?? null,
  }));
}

/// `window.renderTranscript(base64, stick, sequence, mode, place, returnContext)`:
/// the only way native puts content on the page. `mode` is accepted for the
/// benchmark harness and ignored: there is one renderer.
export function renderTranscript(
  base64: string,
  shouldStickToBottom: unknown,
  sequence: number,
  _renderMode?: string,
  place?: ReadingPlace | null,
  returnContext?: ReturnContext | null,
): RenderMetrics {
  const startedAt = performance.now();
  const decodeStartedAt = performance.now();
  const payload = decodePayload(base64);
  const decodeMs = performance.now() - decodeStartedAt;
  const nextSessionKey = returnContext?.sessionKey ?? (payload.projection?.items.at(-1)?.session_id || null);
  const isSessionSwitch =
    Boolean(returnContext?.reset) ||
    (returnContext?.sessionKey != null && returnContext.sessionKey !== activeSessionKey);

  if (isSessionSwitch) {
    heldLive = null;
    resetAgents();
    sendSides = new Map();
    currentItems = [];
    stepLayout = null;
    activeSessionKey = nextSessionKey;
    clearReturnExpiryTimer();
    const saved = parseReadingMemory(returnContext?.memory);
    const isRunning = resolveContextIsRunning(returnContext);
    const coldUnread = !saved && Boolean(returnContext?.initialUnread) && !isRunning;
    hasAppliedColdUnread = Boolean(saved) || coldUnread;
    latestSavedRowTime = null;
    seenThrough = saved?.seenThrough ?? null;
    returnState =
      saved || coldUnread
        ? {
            memory: saved,
            initialUnread: coldUnread,
            isRunning,
            settled: Boolean(returnContext?.settled),
            placed: false,
            until: Date.now() + RETURN_WINDOW_MS,
          }
        : null;
  } else if (returnContext) {
    if (nextSessionKey && activeSessionKey === null) activeSessionKey = nextSessionKey;
    if (returnState && returnContext.settled) {
      returnState.settled = true;
    }
    const isRunning = resolveContextIsRunning(returnContext);
    if (
      returnContext.initialUnread &&
      !isRunning &&
      !hasAppliedColdUnread &&
      !returnState &&
      Boolean(shouldStickToBottom)
    ) {
      hasAppliedColdUnread = true;
      returnState = {
        memory: null,
        initialUnread: true,
        isRunning: false,
        settled: Boolean(returnContext.settled),
        placed: false,
        until: Date.now() + RETURN_WINDOW_MS,
      };
    }
  }

  // While a mid-read restore is armed, never flash to the tail before the
  // remembered row can be placed.
  // Native owns this decision otherwise. Re-reading geometry here is what let
  // a stale opinion override a deliberate scroll away from the bottom.
  setStickToBottom(isAwaitingRestore() ? false : shouldStickToBottom);
  const presentStartedAt = performance.now();
  document.body.dataset.previewSession = nextSessionKey ?? "";
  const clock = payload.projection ? readerClock(payload.projection) : {};
  const presented = payload.projection
    ? presentProjection(payload.projection, clock)
    : { items: payload.items || [], rowTimes: new Map<string, number>() };
  const stacked = stackSteps(presented.items, isStickingToBottom() ? null : stepLayout, presented.rowTimes);
  const items = stampTimes(stacked.items, clock);
  currentRowTimes = stacked.rowTimes;
  latestSavedRowTime = newestTime(items.slice(-32).map((item) => stacked.rowTimes.get(item.id) ?? null));
  stepLayout = stacked.layout;
  const presentMs = payload.projection ? performance.now() - presentStartedAt : 0;
  const root = document.getElementById("root")!;
  // The reader's place, taken before anything changes.
  if (!isStickingToBottom()) captureAnchor();
  // Another session's rows start afresh, even where an id is the same.
  const result = draw(root, items, payload.errorMessage, isSessionSwitch);
  // A reloaded document starts at the top; `place` is where the reader was.
  const placed = place ? nodeForKey(place.key) : null;
  if (placed && place && !isStickingToBottom()) {
    returnState = null;
    clearReturnExpiryTimer();
    showRowAt(placed, place.top);
  } else if (returnState) {
    runPendingReturnPlacement();
  }
  if (isStickingToBottom() && !isAwaitingPlacement() && latestSavedRowTime !== null) {
    seenThrough = latestSavedRowTime;
  }
  const rafStartedAt = performance.now();
  const frame = new Promise<FrameMetrics>((resolve) => {
    requestAnimationFrame(() => {
      resolve({
        raf_ms: performance.now() - rafStartedAt,
        total_ms: performance.now() - startedAt,
      });
    });
  });
  transcriptFrames.set(sequence, frame);
  // The live line is not a row of the transcript: native waits for the row it sent.
  const lastRow = currentItems.filter((item) => item.kind !== "live").at(-1);
  return {
    decode_ms: decodeMs,
    present_ms: presentMs,
    row_count: currentItems.filter((item) => item.kind !== "live").length,
    latest_item_id: lastRow?.id ?? null,
    html_ms: result.html_ms,
    dom_ms: result.dom_ms,
    stick_to_bottom: isStickingToBottom(),
    // Never overwrite a saved place while a return is still waiting for rows.
    reading_memory: readingMemory(),
  };
}
