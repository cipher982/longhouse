import { keyForNode, nodeForKey, reconcile, resetReconciler } from "./reconcile";
import { markdownToHtml } from "./markdown";
import { attachSubmittedInputHandlers } from "./rows";
import {
  captureAnchor,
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
import { presentTranscript } from "../../shared/session/model/presentTranscript";
import { attachSubagentHandlers } from "./subagents";
import { attachToolBodyHandlers } from "./liteBodies";
import { updateRunningTimers } from "./toolCards";
import type { FrameMetrics, RenderMetrics, TranscriptItem, TranscriptPayload, TranscriptProjection } from "./types";

let currentItems: TranscriptItem[] = [];
let heldLive: { sessionId: string; held: ReturnType<typeof holdLive> } | null = null;
let stepLayout: StepLayout | null = null;
const transcriptFrames = new Map<number, Promise<FrameMetrics>>();
let runningTimerHandle: ReturnType<typeof setInterval> | null = null;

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
function presentProjection(projection: TranscriptProjection): TranscriptItem[] {
  const lite = projection.liteBodies;
  return presentTranscript({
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

/// `window.renderTranscript(base64, stick, sequence, mode)`: the only way
/// native puts content on the page. `mode` is accepted for the benchmark
/// harness and ignored: there is one renderer.
export function renderTranscript(
  base64: string,
  shouldStickToBottom: unknown,
  sequence: number,
  _renderMode?: string,
  place?: ReadingPlace | null,
): RenderMetrics {
  const startedAt = performance.now();
  // Native owns this decision. Re-reading geometry here is what let a stale
  // opinion override a deliberate scroll away from the bottom.
  setStickToBottom(shouldStickToBottom);
  const decodeStartedAt = performance.now();
  const payload = decodePayload(base64);
  const decodeMs = performance.now() - decodeStartedAt;
  const presentStartedAt = performance.now();
  document.body.dataset.previewSession = payload.projection?.items.at(-1)?.session_id ?? "";
  const rows = payload.projection ? presentProjection(payload.projection) : payload.items || [];
  const stacked = stackSteps(rows, isStickingToBottom() ? null : stepLayout);
  currentItems = stacked.items;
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
  if (placed && place && !isStickingToBottom()) showRowAt(placed, place.top);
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
  };
}
