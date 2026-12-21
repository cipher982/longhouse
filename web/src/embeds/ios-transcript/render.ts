import { itemReconcilerKeys, keyForNode, nodeForKey, reconcile, resetReconciler } from "./reconcile";
import { markdownToHtml } from "./markdown";
import { attachSubmittedInputHandlers } from "./rows";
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
import { stackSteps, type StepLayout } from "./stackSteps";
import { holdLive, unsavedLive, withLive } from "../../shared/session/model/liveItems";
import { isLivePreviewEvent } from "../../shared/session/model/timelineModel";
import type { AgentSessionProjectionItem } from "../../shared/api/agents";
import { presentTranscriptWithTimes } from "../../shared/session/model/presentTranscript";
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
import { attachSubagentHandlers } from "./subagents";
import { attachToolBodyHandlers } from "./liteBodies";
import { updateRunningTimers } from "./toolCards";
import type { FrameMetrics, RenderMetrics, TranscriptItem, TranscriptPayload, TranscriptProjection } from "./types";

const RETURN_STICK_THRESHOLD = 24;

let currentItems: TranscriptItem[] = [];
let heldLive: { sessionId: string; held: ReturnType<typeof holdLive> } | null = null;
let stepLayout: StepLayout | null = null;
let activeSessionKey: string | null = null;
let returnState: { memory: ReadingMemory | null; initialUnread: boolean; isRunning: boolean; settled: boolean; until: number } | null = null;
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

function finalizeReturnWithoutPlacement(): void {
  const wasAwaitingRestore = Boolean(returnState?.memory && !returnState.memory.atBottom);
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

/// The live preview native sends along with the saved rows. A reply is held
/// until its saved row is drawn; a call or thought in progress is the dock's
/// and never adds a row.
function withoutLiveWork(items: AgentSessionProjectionItem[], provider?: string | null): AgentSessionProjectionItem[] {
  const saved = items.filter((item) => !isLivePreviewEvent(item.event));
  const live = items.find((item) => isLivePreviewEvent(item.event) && !item.event?.tool_name && item.event?.role === "assistant");
  const sessionId = items[items.length - 1]?.session_id ?? "";
  const before = heldLive?.sessionId === sessionId ? heldLive.held : [];
  const event = live?.event;
  const held = unsavedLive(
    holdLive(
      before,
      event
        ? {
            event_id: Number(/\d+/.exec(String(event.id))?.[0] ?? 0),
            text: event.content_text ?? "",
            role: event.role,
            event_origin: "live_provisional",
            timestamp: event.timestamp,
            is_provisional: true,
            is_complete: false,
            is_stale: false,
            tool_name: null,
          }
        : null,
    ),
    saved,
  );
  heldLive = { sessionId, held };
  return withLive(saved, held, sessionId, { rows: false, provider });
}

/// Native sends served events and its own state; the shared model builds the
/// rows, so this document and the web timeline cannot disagree.
function presentProjection(projection: TranscriptProjection): { items: TranscriptItem[]; rowTimes: Map<string, number> } {
  const lite = projection.liteBodies;
  return presentTranscriptWithTimes({
    items: withoutLiveWork(projection.items, projection.provider),
    subagents: projection.subagents,
    serverUrl: projection.serverUrl ? "lh-media://server" : undefined,
    provider: projection.provider,
    overlay: projection.overlay,
    liteBodies: lite
      ? {
          bodies: new Map((lite.bodies ?? []).map((body) => [body.cursor, body])),
          loading: new Set(lite.loading ?? []),
          failed: new Set(lite.failed ?? []),
          unavailable: new Set(lite.unavailable ?? []),
        }
      : undefined,
  });
}

function attachExpandHandlers(scope: ParentNode = document): void {
  attachSubagentHandlers(scope);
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
  if (returnState) return null;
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
  if (placement.kind === "place") {
    returnState = null;
    clearReturnExpiryTimer();
    const targetNode = nodeForKey(placement.target.key);
    if (targetNode) {
      showRowAt(targetNode, placement.target.gap);
      setStickToBottom(distanceFromBottom() < RETURN_STICK_THRESHOLD);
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
        until: Date.now() + RETURN_WINDOW_MS,
      };
    }
  }

  // While a mid-read restore is armed, never flash to the tail before the
  // remembered row can be placed.
  const awaitingRestore = Boolean(returnState?.memory && !returnState.memory.atBottom);
  // Native owns this decision otherwise. Re-reading geometry here is what let
  // a stale opinion override a deliberate scroll away from the bottom.
  setStickToBottom(awaitingRestore ? false : shouldStickToBottom);
  const presentStartedAt = performance.now();
  document.body.dataset.previewSession = nextSessionKey ?? "";
  const presented = payload.projection
    ? presentProjection(payload.projection)
    : { items: payload.items || [], rowTimes: new Map<string, number>() };
  const stacked = stackSteps(presented.items, isStickingToBottom() ? null : stepLayout, presented.rowTimes);
  currentItems = stacked.items;
  currentRowTimes = stacked.rowTimes;
  latestSavedRowTime = newestTime(currentItems.slice(-32).map((item) => stacked.rowTimes.get(item.id) ?? null));
  stepLayout = stacked.layout;
  const presentMs = payload.projection ? performance.now() - presentStartedAt : 0;
  const root = document.getElementById("root")!;
  // The reader's place, taken before anything changes.
  if (!isStickingToBottom()) captureAnchor();
  const result = reconcile(root, currentItems, payload.errorMessage, attachExpandHandlers);
  syncRunningTimerInterval(root);
  retargetAnchor(result.replaced);
  settle("render");
  // A reloaded document starts at the top; `place` is where the reader was.
  const placed = place ? nodeForKey(place.key) : null;
  if (placed && place && !isStickingToBottom()) {
    returnState = null;
    clearReturnExpiryTimer();
    showRowAt(placed, place.top);
  } else if (returnState) {
    runPendingReturnPlacement();
  }
  if (isStickingToBottom() && !returnState && latestSavedRowTime !== null) {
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
  return {
    decode_ms: decodeMs,
    present_ms: presentMs,
    row_count: currentItems.length,
    latest_item_id: currentItems.length > 0 ? currentItems[currentItems.length - 1].id : null,
    html_ms: result.html_ms,
    dom_ms: result.dom_ms,
    stick_to_bottom: isStickingToBottom(),
    // Never overwrite a saved place while a return is still waiting for rows.
    reading_memory: returnState ? null : readingMemory(),
  };
}
