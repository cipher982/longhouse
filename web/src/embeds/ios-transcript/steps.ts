// A stacked run of steps: one row that names how much work it holds and builds
// the rows inside only when it is opened (a long turn holds hundreds).
import { escapeHtml } from "./escape";
import { renderItem } from "./rows";
import { rowTime } from "./rowTimes";
import { failurePreviewNote, runningOutputTail } from "./toolCards";
import type { TranscriptItem } from "./types";

type Attach = (scope: ParentNode) => void;

const rowsOf = new WeakMap<Element, TranscriptItem[]>();

export function stepsRow(item: TranscriptItem): string {
  const tone = item.status?.endsWith("running") ? "steps-running" : "steps-failed";
  const status = item.status ? `<span class="${tone}">${escapeHtml(item.status)}</span>` : "";
  return `
        <details class="steps row" data-testid="session-steps" data-open-key="${escapeHtml(item.id)}">
          <summary>
            <span class="steps-count">${escapeHtml(item.title || "")}</span>
            <span class="steps-hint">${escapeHtml(item.subtitle || "")}</span>
            ${status}
            ${rowTime(item)}
          </summary>
          <div class="steps-body"></div>
        </details>${runningOutputTail(item.output)}${failurePreviewNote(item)}
      `;
}

export function rememberSteps(nodes: Element[], item: TranscriptItem, attach: Attach): void {
  const details = nodes.find((node) => node.matches("details.steps"));
  if (!details) return;
  rowsOf.set(details, item.steps || []);
  details.addEventListener("toggle", () => {
    if ((details as HTMLDetailsElement).open) fillSteps(details, attach);
  });
}

/** Max rows shown directly when a steps stack opens before folding older rows behind one button. */
export const STEPS_OVERFLOW_VISIBLE = 16;

export function fillSteps(details: Element, attach: Attach): void {
  const rows = rowsOf.get(details);
  const body = details.querySelector(":scope > .steps-body");
  if (!rows || !body || body.childElementCount > 0) return;
  const earlierCount = Math.max(0, rows.length - STEPS_OVERFLOW_VISIBLE);
  if (earlierCount > 0) {
    const earlierHtml = rows.slice(0, earlierCount).map((row) => renderItem(row, -1)).join("");
    const latestHtml = rows.slice(earlierCount).map((row) => renderItem(row, -1)).join("");
    body.innerHTML =
      `<button type="button" class="passive-earlier-btn">Show ${earlierCount} earlier</button>` +
      `<div class="passive-earlier" hidden>${earlierHtml}</div>` +
      latestHtml;
  } else {
    body.innerHTML = rows.map((row) => renderItem(row, -1)).join("");
  }
  attach(body);
}
