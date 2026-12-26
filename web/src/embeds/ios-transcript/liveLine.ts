// The line that closes an open session's transcript: what the agent thinks,
// writes or waits on right now, at one height (the web's LiveLine.tsx). A tap
// opens the whole command and its newest output. At rest it says how long ago
// anything last happened. The subagents at work are listed under it, the one
// place the transcript says they run.
import { escapeHtml } from "./escape";
import { parseUTC } from "../../shared/lib/dateUtils";
import { formatRunningElapsed, isStaleRunningStart } from "./toolCards";
import type { LiveAgent, TranscriptItem } from "./types";

/** A step shorter than this never shows a clock, unless it has a timeout. */
const CLOCK_FROM_S = 2;
/** A wide fan-out may not push the conversation off the screen (the web's SubagentRows.tsx). */
const AGENTS_SHOWN = 6;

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

function agentRow(agent: LiveAgent, nowMs: number): string {
  const startedMs = agent.startedAt ? parseUTC(agent.startedAt).getTime() : Number.NaN;
  const status = escapeHtml(agent.status);
  const inner =
    `<span class="subagent-dot status-${status}" aria-hidden="true"></span>` +
    `<span class="live-agent-title">${escapeHtml(agent.title)}</span>` +
    `<span class="${agent.status === "running" ? "sr-only" : "live-note"}">${status}</span>` +
    (isStaleRunningStart(startedMs, nowMs)
      ? ""
      : `<span class="live-clock" data-started-at-ms="${Math.round(startedMs)}">${formatRunningElapsed(startedMs, nowMs)}</span>`);
  return agent.sessionId
    ? `<li><button type="button" class="live-agent" data-subagent-session="${escapeHtml(agent.sessionId)}">${inner}</button></li>`
    : `<li><div class="live-agent">${inner}</div></li>`;
}

function agentList(agents: readonly LiveAgent[], nowMs: number): string {
  // One more row costs what the line that hides it would.
  const cut = agents.length <= AGENTS_SHOWN + 1 ? agents.length : AGENTS_SHOWN;
  const list = (shown: readonly LiveAgent[]) => `<ul class="live-agents" aria-label="Subagents at work">${shown.map((agent) => agentRow(agent, nowMs)).join("")}</ul>`;
  const more = agents.length - cut;
  return (
    list(agents.slice(0, cut)) +
    (more > 0 ? `<details class="live-more" data-open-key="live-agents"><summary>${more} more</summary>${list(agents.slice(cut))}</details>` : "")
  );
}

export function liveLine(item: TranscriptItem, nowMs: number = Date.now()): string {
  const live = item.live;
  if (!live) return "";
  // Only a new step fades in: more output or a second call redraws the same one.
  const isNew = shownKey !== null && shownKey !== live.key;
  shownKey = live.key;

  const agents = live.agents ?? [];
  if (live.step === "rest" && agents.length === 0) {
    const ago = live.sinceMs != null ? `<span data-ago-ms="${live.sinceMs}">${agoText(live.sinceMs, nowMs)}</span>` : "";
    return `<div class="live row" data-testid="session-live-line" data-step="rest"><div class="live-line">${ago}</div></div>`;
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
  const listed = agents.length > 0 ? agentList(agents, nowMs) : "";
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
