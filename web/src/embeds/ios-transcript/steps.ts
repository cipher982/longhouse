// A stacked run of steps: one row that names how much work it holds and builds
// the rows inside only when it is opened (a long turn holds hundreds).
import { escapeHtml } from "./escape";
import { renderItem } from "./rows";
import { failurePreviewNote } from "./toolCards";
import type { TranscriptItem } from "./types";

type Attach = (scope: ParentNode) => void;

const rowsOf = new WeakMap<Element, TranscriptItem[]>();

export function stepsRow(item: TranscriptItem): string {
  const failed = item.status ? `<span class="steps-failed">${escapeHtml(item.status)}</span>` : "";
  return `
        <details class="steps row" data-testid="session-steps" data-open-key="${escapeHtml(item.id)}">
          <summary>
            <span class="steps-count">${escapeHtml(item.title || "")}</span>
            <span class="steps-hint">${escapeHtml(item.subtitle || "")}</span>
            ${failed}
          </summary>
          <div class="steps-body"></div>
        </details>${failurePreviewNote(item)}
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

export function fillSteps(details: Element, attach: Attach): void {
  const rows = rowsOf.get(details);
  const body = details.querySelector(":scope > .steps-body");
  if (!rows || !body || body.childElementCount > 0) return;
  body.innerHTML = rows.map((row) => renderItem(row, -1)).join("");
  attach(body);
}
