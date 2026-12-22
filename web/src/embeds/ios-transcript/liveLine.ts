// The line that closes an open session's transcript: what the agent thinks,
// writes or waits on right now, at one height (the web's LiveLine.tsx). A tap
// opens the whole command and its newest output.
import { escapeHtml } from "./escape";
import { formatRunningElapsed } from "./toolCards";
import type { TranscriptItem } from "./types";

/** A step shorter than this never shows a clock, unless it has a timeout. */
const CLOCK_FROM_S = 2;

let shownKey: string | null = null;

export function liveLine(item: TranscriptItem, nowMs: number = Date.now()): string {
  const live = item.live;
  if (!live) return "";
  // Only a new step fades in: more output or a second call redraws the same one.
  const isNew = shownKey !== null && shownKey !== live.key;
  shownKey = live.key;

  const seconds = live.sinceMs != null ? Math.max(0, (nowMs - live.sinceMs) / 1000) : null;
  // The clock, the warmth and the timeout's bar all run from the step's start,
  // so a redraw picks them up where they were.
  const since = seconds != null ? ` style="--live-age:-${seconds.toFixed(1)}s;--live-timeout:${live.timeoutSeconds ?? 0}s"` : "";
  const from = live.timeoutSeconds ? 0 : CLOCK_FROM_S;
  const clock =
    live.sinceMs != null
      ? `<span class="live-clock"><span data-started-at-ms="${Math.round(live.sinceMs)}" data-clock-from="${from}">${
          seconds! >= from ? formatRunningElapsed(live.sinceMs, nowMs) : ""
        }</span>${live.timeoutSeconds ? `<span class="live-timeout"> / ${formatRunningElapsed(0, live.timeoutSeconds * 1000)}</span>` : ""}</span>`
      : "";
  const line = `
            <span class="live-node" aria-hidden="true"></span>
            ${live.isCommand ? '<span class="live-prompt" aria-hidden="true">$</span>' : ""}
            <span class="live-text${live.isCommand ? " is-command" : ""}">${escapeHtml(live.text)}</span>
            ${live.note ? `<span class="live-note">${escapeHtml(live.note)}</span>` : ""}
            ${clock}
            ${live.timeoutSeconds ? '<span class="live-bar" aria-hidden="true"></span>' : ""}`;
  const attributes = `class="live row${isNew ? " is-new" : ""}" data-testid="session-live-line" data-step="${live.step}"${since}`;
  if (live.calls.length === 0) return `<div ${attributes}><div class="live-line">${line}</div></div>`;
  const calls = live.calls
    .map(
      (call) => `
            <div class="live-call">
              ${call.text ? `<p>${escapeHtml(call.text)}</p>` : ""}
              ${call.target ? `<pre><code>${call.isCommand ? "$ " : ""}${escapeHtml(call.target)}</code></pre>` : ""}
              ${call.output ? `<pre class="live-output"><code>${escapeHtml(call.output)}</code></pre>` : ""}
            </div>`,
    )
    .join("");
  return `
        <details ${attributes} data-open-key="${escapeHtml(live.key)}">
          <summary class="live-line">${line}</summary>
          <div class="live-body">${calls}</div>
        </details>`;
}
