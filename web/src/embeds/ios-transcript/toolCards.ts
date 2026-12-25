import { normalizePlanStatus, planFromToolInput } from "../../shared/session/model/planSteps";
import { renderDiff } from "./diffs";
import { escapeHtml } from "./escape";
import { mediaStrip } from "./media";
import { rowTime } from "./rowTimes";
import { subagentNode } from "./subagents";
import type { ToolCall, TranscriptItem } from "./types";

/// A lite page sent this row's bodies as previews. Expanding asks native for
/// the full ones (`liteBodies.ts`); the open key keeps the row open across the
/// re-render that delivers them.
function bodyAttributes(item: TranscriptItem): string {
  const cursors = item.bodyCursors || [];
  const openKey = ' data-open-key="row:' + escapeHtml(item.id) + '"';
  return cursors.length ? openKey + ' data-body-cursors="' + escapeHtml(cursors.join(" ")) + '"' : openKey;
}

const BODY_NOTES: Record<string, string> = {
  loading: "Loading the full output…",
  failed: "Couldn't load the full output; this is a preview. Reopen the row in a few seconds to try again.",
  unavailable: "The full output is no longer available; this is a preview.",
  preview: "This is a preview of the output.",
};

function bodyNote(item: TranscriptItem): string {
  if (!(item.bodyCursors || []).length) return "";
  const text = BODY_NOTES[item.bodyState || "preview"] || BODY_NOTES.preview;
  return '<p class="body-note" role="status">' + escapeHtml(text) + "</p>";
}

const MAX_LIVE_RUNNING_ELAPSED_MS = 86_400_000;

export function isStaleRunningStart(startedAtMs: number, nowMs: number = Date.now()): boolean {
  return !Number.isFinite(startedAtMs) || nowMs - startedAtMs > MAX_LIVE_RUNNING_ELAPSED_MS;
}

export function formatRunningElapsed(startedAtMs: number, nowMs: number = Date.now()): string {
  const total = Math.max(0, Math.floor((nowMs - startedAtMs) / 1000));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const seconds = total % 60;
  const pad = (n: number) => String(n).padStart(2, "0");
  if (hours > 0) return `${hours}:${pad(minutes)}:${pad(seconds)}`;
  return `${minutes}:${pad(seconds)}`;
}

/** The last two lines a running call printed, under its row or the stack that holds it. */
export function runningOutputTail(output: string | null | undefined): string {
  const tail = runningTailPreview(output);
  return tail ? '<div class="running-output-tail"><pre><code>' + escapeHtml(tail) + "</code></pre></div>" : "";
}

function runningTailPreview(output: string | null | undefined): string {
  const lines = (output || "")
    .replace(/\r\n?/g, "\n")
    .split("\n")
    .map((line) => line.trimEnd())
    .filter((line) => line.trim().length > 0);
  if (!lines.length) return "";
  return lines.slice(-2).join("\n");
}

export function updateRunningTimers(scope: ParentNode = document, nowMs: number = Date.now()): number {
  const nodes = scope.querySelectorAll<HTMLElement>("[data-started-at-ms]");
  let updated = 0;
  for (const el of nodes) {
    const raw = Number(el.getAttribute("data-started-at-ms"));
    if (isStaleRunningStart(raw, nowMs)) continue;
    const from = Number(el.getAttribute("data-clock-from") ?? 0);
    el.textContent = nowMs - raw >= from * 1000 ? formatRunningElapsed(raw, nowMs) : "";
    updated += 1;
  }
  return updated;
}

/** Sits outside <details> so it needs no tap (R4). */
export function failurePreviewNote(item: TranscriptItem): string {
  return item.failurePreview
    ? '<div class="failure-preview" role="note"><span class="sr-only">Error output: </span><pre>' +
        escapeHtml(item.failurePreview) +
        "</pre></div>"
    : "";
}

const PLAN_CHECK =
  '<svg viewBox="0 0 12 12" width="9" height="9"><path d="M2.5 6.2 5 8.6l4.6-5.2" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/></svg>';
const PLAN_STATUS_WORD = { completed: "done", in_progress: "in progress", pending: "not started", skipped: "skipped", failed: "failed" };

/** A plan call's steps as the dock's stepper: check, ring or number on a rail. */
function renderPlan(input: string | null | undefined): string {
  const plan = planFromToolInput(input);
  if (!plan) return "";
  const steps = plan.items
    .map((item, index) => {
      const status = normalizePlanStatus(item.status);
      const title = (status === "in_progress" && item.active_title) || item.title;
      const node =
        status === "completed"
          ? PLAN_CHECK
          : status === "failed"
            ? "×"
            : status === "skipped"
              ? "–"
              : status === "in_progress"
                ? '<span class="plan-node-core"></span>'
                : String(index + 1);
      return (
        `<li class="plan-step plan-step--${status}" aria-label="${escapeHtml(`${title}, ${PLAN_STATUS_WORD[status]}`)}">` +
        `<span class="plan-node plan-node--${status}" aria-hidden="true">${node}</span>` +
        `<span class="plan-title">${escapeHtml(title)}</span></li>`
      );
    })
    .join("");
  const note = plan.explanation ? `<li class="plan-note">${escapeHtml(plan.explanation)}</li>` : "";
  return `<div class="section-label">Plan</div><ol class="plan-steps" data-testid="tool-plan-steps">${note}${steps}</ol>`;
}

export function toolDetails(item: TranscriptItem): string {
  // A failure is never hidden behind a duration: the exit chip wins (R4).
  const isFailure =
    !!item.failurePreview || (typeof item.status === "string" && (item.status.indexOf("exit ") === 0 || item.status === "failed"));
  const meta =
    item.status === "running"
      ? "running"
      : item.status === "dropped"
        ? "dropped"
        : item.status === "orphan"
          ? "orphan"
          : isFailure
            ? "failed"
            : "";
  const hasFreshRunningClock =
    item.status === "running" &&
    typeof item.startedAtMs === "number" &&
    Number.isFinite(item.startedAtMs) &&
    !isStaleRunningStart(item.startedAtMs);
  const runningClock = hasFreshRunningClock ? formatRunningElapsed(item.startedAtMs as number) : null;
  const status = isFailure ? item.status || "failed" : runningClock || item.duration || item.status || "";
  const metaAttr = hasFreshRunningClock
    ? ` data-started-at-ms="${Math.round(item.startedAtMs as number)}"`
    : "";
  // A step trailing a commentary line drops its tool title, so its stated
  // intent leads the row; elsewhere the intent is a note beside the subtitle.
  const subtitleText =
    item.narrationTrail && item.toolIntent ? item.toolIntent : item.subtitle || item.toolIntent || "";
  const intentNote =
    item.toolIntent && item.toolIntent !== subtitleText
      ? `<span class="tool-intent">${escapeHtml(item.toolIntent)}</span>`
      : "";
  // A diff replaces the raw input block when the edit shape is known (R3);
  // a plan-writing call reads as the plan it wrote.
  const diffHtml = renderDiff(item.diff);
  const planHtml = diffHtml || !item.plan ? "" : renderPlan(item.input);
  const input = diffHtml
    ? diffHtml
    : planHtml
      ? planHtml
      : item.input
      ? '<div class="section-label">Input</div><pre><code>' + escapeHtml(item.input) + "</code></pre>"
      : "";
  const media = mediaStrip(item.media || []);
  const provenance = (item.calls || [])
    .map((call) => {
      const childInput = call.input ? "<pre><code>" + escapeHtml(call.input) + "</code></pre>" : "";
      const rawInput = call.rawInput ? "<pre><code>" + escapeHtml(call.rawInput) + "</code></pre>" : "";
      return (
        '<details class="raw-disclosure"><summary>' +
        escapeHtml(call.title || "Provider evidence") +
        "</summary>" +
        childInput +
        rawInput +
        "</details>"
      );
    })
    .join("");
  let output = "";
  if (item.output) {
    output = '<div class="section-label">Output</div><pre><code>' + escapeHtml(item.output) + "</code></pre>";
  } else if (item.status === "running") {
    output = '<div class="section-label">Output</div><p>Running...</p>';
  } else if (item.status === "dropped") {
    output = "<p>No result recorded, likely dropped during ingest.</p>";
  } else if (item.status === "failed" && !item.failurePreview) {
    output = "<p>The tool failed without recording any output.</p>";
  }
  const preview = failurePreviewNote(item);
  const runningTail = item.status === "running" ? runningOutputTail(item.output) : "";
  return `
        <details class="tool row${item.narrationTrail ? " trail" : ""}"${bodyAttributes(item)}>
          <summary>
            ${item.status === "running" ? `<span class="run-dot${hasFreshRunningClock ? " live" : ""}" aria-hidden="true"></span>` : ""}
            ${item.narrationTrail && item.toolIntent ? "" : `<span class="tool-title">${escapeHtml(item.title || "Tool")}</span>`}
            <span class="tool-subtitle">${escapeHtml(subtitleText)}</span>
            ${intentNote}
            <span class="tool-meta ${meta}"${metaAttr}>${escapeHtml(status)}</span>
            ${rowTime(item)}
          </summary>
          <div class="details-body">${input}${provenance}${output}${media}${bodyNote(item)}</div>
        </details>
        ${runningTail}
        ${preview}
        ${subagentNode(item)}
      `;
}

export function activityGroup(item: TranscriptItem): string {
  const all = item.calls || [];
  const visibleLimit = 8;
  const earlierCount = Math.max(0, all.length - visibleLimit);
  const renderCall = (call: ToolCall) => {
    const input = call.input ? '<div class="section-label">Input</div><pre><code>' + escapeHtml(call.input) + "</code></pre>" : "";
    const rawInput = call.rawInput
      ? '<details class="raw-disclosure"><summary>Raw enclosing wrapper</summary><pre><code>' +
        escapeHtml(call.rawInput) +
        "</code></pre></details>"
      : "";
    const output = call.output ? '<div class="section-label">Output</div><pre><code>' + escapeHtml(call.output) + "</code></pre>" : "";
    const media = mediaStrip(call.media || []);
    const intent = call.toolIntent ? `<div class="tool-intent">${escapeHtml(call.toolIntent)}</div>` : "";
    return `
          <div class="passive-call">
            <div class="passive-call-title">${escapeHtml(call.title || "Tool")}</div>
            <div class="passive-call-subtitle">${escapeHtml(call.subtitle || "")}</div>
            ${intent}${input}${rawInput}${output}${media}
          </div>
        `;
  };
  const earlierHtml = earlierCount > 0 ? all.slice(0, earlierCount).map(renderCall).join("") : "";
  const latestHtml = all.slice(earlierCount).map(renderCall).join("");
  const earlierControl =
    earlierCount > 0
      ? `<button type="button" class="passive-earlier-btn">Show ${earlierCount} earlier</button><div class="passive-earlier" hidden>${earlierHtml}</div>`
      : "";
  return `
        <details class="passive row${item.narrationTrail ? " trail" : ""}"${bodyAttributes(item)}>
          <summary>
            <span class="tool-title">${escapeHtml(item.title || "Activity")}</span>
            <span class="tool-subtitle">${escapeHtml(item.subtitle || "")}</span>
          </summary>
          <div class="details-body">${earlierControl}${latestHtml}${bodyNote(item)}</div>
        </details>
        ${subagentNode(item)}
      `;
}

export function question(item: TranscriptItem): string {
  const options = (item.calls || [])
    .map(
      (call) => `
        <div class="question-option" aria-disabled="true">
          <span class="question-option-title">${escapeHtml(call.title || "")}</span>
          ${call.subtitle ? `<span class="question-option-subtitle">${escapeHtml(call.subtitle)}</span>` : ""}
        </div>
      `,
    )
    .join("");
  return `
        <article class="row question">
          <div class="question-eyebrow">Needs answer${rowTime(item)}</div>
          <div class="question-title">${escapeHtml(item.title || "Question")}</div>
          <div class="question-subtitle">${escapeHtml(item.subtitle || "Waiting for your answer")}</div>
          <div class="question-body">${escapeHtml(item.body || "Claude is waiting for your answer.")}</div>
          ${options ? `<div class="question-options" aria-label="Answer options">${options}</div>` : ""}
        </article>
      `;
}
