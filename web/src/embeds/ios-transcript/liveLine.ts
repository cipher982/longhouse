// The line that closes an open session's transcript: what the agent thinks,
// writes or waits on right now, at one height (the web's LiveLine.tsx). A tap
// opens the whole command and its newest output. At rest it says how long ago
// anything last happened. The agents at work branch off under it (agents.ts).
import { escapeHtml } from "./escape";
import { agentsHtml } from "./agents";
import { formatRunningElapsed } from "./toolCards";
import type { TranscriptItem } from "./types";

/** A step shorter than this never shows a clock, unless it has a timeout. */
const CLOCK_FROM_S = 2;

let shownKey: string | null = null;

/** "12 min ago", "1h 12m ago", "3d ago". */
export function agoText(sinceMs: number, nowMs = Date.now()): string {
  const minutes = Math.floor((nowMs - sinceMs) / 60_000);
  const hours = Math.floor(minutes / 60);
  if (minutes < 1) return "just now";
  if (hours < 1) return `${minutes} min ago`;
  if (hours < 24) return `${hours}h ${minutes % 60}m ago`;
  return `${Math.floor(hours / 24)}d ago`;
}

export function updateAgo(): void {
  for (const label of document.querySelectorAll<HTMLElement>("[data-ago-ms]")) {
    label.textContent = agoText(Number(label.dataset.agoMs));
  }
}

export function liveLine(item: TranscriptItem, nowMs: number = Date.now()): string {
  const live = item.live;
  if (!live) return "";
  // Only a new step fades in: more output or a second call redraws the same one.
  const isNew = shownKey !== null && shownKey !== live.key;
  shownKey = live.key;

  const listed = live.agents ? agentsHtml(live.agents, nowMs) : "";
  if (live.key === "rest") {
    const ago = live.sinceMs != null ? `<span data-ago-ms="${live.sinceMs}">${agoText(live.sinceMs, nowMs)}</span>` : "";
    return `<div class="live row" data-testid="session-live-line" data-step="rest"><div class="live-line">${ago}</div>${listed}</div>`;
  }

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
  const attributes = `class="live row${listed ? " has-agents" : ""}${isNew ? " is-new" : ""}" data-testid="session-live-line" data-step="${live.step}"${since}`;
  if (live.calls.length === 0) return `<div ${attributes}><div class="live-line">${line}</div>${listed}</div>`;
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
  const opened = `
          <summary class="live-line">${line}</summary>
          <div class="live-body">${calls}</div>`;
  const openKey = `data-open-key="${escapeHtml(live.key)}"`;
  // The list stands outside the disclosure: closing the command must not hide who runs.
  return listed
    ? `<div ${attributes}><details ${openKey}>${opened}</details>${listed}</div>`
    : `<details ${attributes} ${openKey}>${opened}</details>`;
}
