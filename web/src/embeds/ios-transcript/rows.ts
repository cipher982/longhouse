import { postToNative } from "./bridge";
import { FALLBACK_ATTACHMENT } from "./delegates";
import { escapeHtml } from "./escape";
import { markdownToHtml } from "./markdown";
import { mediaStrip } from "./media";
import { thoughtProse } from "../../shared/session/model/thoughtProse";
import {
  summarizeApiError,
  summarizeProviderNotice,
  summarizeTaskNotification,
} from "../../shared/session/model/providerNotice";
import {
  isReceiptMarkKind,
  RECEIPT_MARK_LABEL,
  receiptMarkSvg,
  type ReceiptMarkKind,
} from "../../shared/session/receiptMark";
import { COPIED_MS, copyMarkSvg } from "../../shared/session/copyMark";
import { liveLine } from "./liveLine";
import { rowTime } from "./rowTimes";
import { stepsRow } from "./steps";
import { activityGroup, question, toolDetails } from "./toolCards";
import type { TranscriptItem } from "./types";

function renderApiErrorBlock(
  apiError: Record<string, unknown>,
  body?: string | null,
  recovered = false,
  openKey?: string,
  time = "",
): string {
  const summary = summarizeApiError(apiError, body);
  const badgeHtml = summary.badge ? `<span class="api-error-badge">${escapeHtml(summary.badge)}</span>` : "";
  const recoveredClass = recovered ? " recovered" : "";
  const sentenceHtml = summary.sentence
    ? `<div class="api-error-sentence" data-testid="session-api-error-advice">${escapeHtml(summary.sentence)}</div>`
    : "";
  if (summary.detail) {
    const openKeyAttr = openKey ? ` data-open-key="${escapeHtml(openKey)}"` : "";
    const defaultOpen = !recovered && summary.failureClass === "other" ? " open" : "";
    return `
        <details class="tool row notice api-error-notice${recoveredClass}" data-testid="session-api-error-notice"${openKeyAttr}${defaultOpen}>
          <summary>
            ${badgeHtml}
            <span class="tool-title">${escapeHtml(summary.title)}</span>
            ${time}
          </summary>
          <div class="details-body"><pre><code>${escapeHtml(summary.detail)}</code></pre></div>
        </details>
        ${sentenceHtml}
      `;
  }
  return `
        <div class="tool row notice static api-error-notice${recoveredClass}" data-testid="session-api-error-notice">
          <div class="tool-head">${badgeHtml}<span class="tool-title">${escapeHtml(summary.title)}</span>${time}</div>
        </div>
        ${sentenceHtml}
      `;
}

/**
 * The line under a message: its copy button, then what the row says about
 * itself (a receipt here, the turn footer in `renderItem`), so the button costs
 * no extra line. An assistant's interim narration has no such line and would
 * gain one per remark; it stays selectable text.
 */
function messageFoot(item: TranscriptItem, content = ""): string {
  const isCopyable = Boolean(item.body?.trim()) && !item.streaming && item.phase !== "commentary";
  const copy = isCopyable
    ? `<button type="button" class="copy-message" data-copy-message="${escapeHtml(item.id)}" aria-label="Copy message">${copyMarkSvg("copy")}</button>`
    : "";
  return copy || content ? `<div class="message-foot">${copy}${content}</div>` : "";
}

/** Copies through the app: the document's own clipboard needs a secure origin. */
export function attachCopyHandlers(scope: ParentNode, textFor: (id: string) => string | null): void {
  for (const button of scope.querySelectorAll<HTMLButtonElement>("[data-copy-message]")) {
    let timer: ReturnType<typeof setTimeout> | undefined;
    button.addEventListener("click", () => {
      const text = textFor(button.dataset.copyMessage ?? "");
      if (!text || !postToNative({ type: "copyMessage", text })) return;
      button.classList.add("copied");
      button.innerHTML = copyMarkSvg("copied");
      button.setAttribute("aria-label", "Copied");
      clearTimeout(timer);
      timer = setTimeout(() => {
        button.classList.remove("copied");
        button.innerHTML = copyMarkSvg("copy");
        button.setAttribute("aria-label", "Copy message");
      }, COPIED_MS);
    });
  }
}

export function message(item: TranscriptItem, index: number, recovered = false): string {
  const body = item.role === "assistant" ? markdownToHtml(item.body || "") : escapeHtml(item.body || "");
  const expand = item.collapsed ? `<button class="expand" data-expand-index="${index}">Show full message</button>` : "";
  const media = mediaStrip(item.media || []);
  if (item.role === "user") {
    const n = item.attachedImages || 0;
    const thumbs = (item.attachmentThumbs || [])
      .map(
        (url) =>
          `<a class="attached-thumb" href="${escapeHtml(url)}" target="_blank" rel="noreferrer noopener"><img src="${escapeHtml(url)}" alt="Attached image" loading="lazy" data-fallback="${FALLBACK_ATTACHMENT}"></a>`,
      )
      .join("");
    const attached = thumbs
      ? `<div class="attached-thumbs" data-testid="session-attached-thumbs">${thumbs}</div>`
      : n > 0
        ? `<div class="attached-chip" data-testid="session-attached-images">${n === 1 ? "1 image attached" : `${n} images attached`}</div>`
        : "";
    const cmd = item.command;
    const chipClass =
      cmd?.tone === "warn" ? "cmd-chip warn" : cmd?.tone === "bad" ? "cmd-chip bad" : "cmd-chip";
    const bubbleContent = cmd
      ? `<span class="${chipClass}" data-testid="session-command-chip">${escapeHtml(cmd.token)}</span>${cmd.bodyAfterToken ? escapeHtml(cmd.bodyAfterToken) : ""}`
      : body;
    const receiptHtml = (() => {
      if (cmd?.label) {
        const mark = cmd.spinner
          ? '<span class="cmd-spin" aria-hidden="true"></span>'
          : cmd.dot
            ? '<span class="cmd-dot" aria-hidden="true"></span>'
            : "";
        const line = `${mark}<span>${escapeHtml(cmd.label)}</span>`;
        const idAttr = item.origin === "longhouse" ? ' id="session-chat-input-origin-longhouse"' : "";
        if (cmd.popoverSource) {
          const title = cmd.popoverTitle ? `<div class="cmd-tip-title">${escapeHtml(cmd.popoverTitle)}</div>` : "";
          const desc = cmd.popoverDescription
            ? `<div class="cmd-tip-desc">&ldquo;${escapeHtml(cmd.popoverDescription)}&rdquo;</div>`
            : "";
          const src = `<div class="cmd-tip-src">${escapeHtml(cmd.popoverSource)}</div>`;
          return `<details${idAttr} class="cmd-receipt-details ${escapeHtml(cmd.tone)}" data-testid="session-command-receipt" data-open-key="cmd:${escapeHtml(item.id)}"><summary class="cmd-receipt ${escapeHtml(cmd.tone)}">${line}</summary><div class="cmd-tip">${title}${desc}${src}</div></details>`;
        }
        return `<div${idAttr} class="cmd-receipt ${escapeHtml(cmd.tone)}" data-testid="session-command-receipt">${line}</div>`;
      }
      // In the transcript, so the agent has it: the send's two ticks stay.
      return item.origin === "longhouse"
        ? `<div id="session-chat-input-origin-longhouse" class="origin" aria-label="Sent via Longhouse">${receiptMarkHtml("delivered")}Longhouse</div>`
        : "";
    })();
    return `
          <div class="row message user">
            <div>
              ${item.body ? `<div class="bubble">${bubbleContent}</div>` : ""}
              ${attached}
              ${media}
              ${expand}
              ${messageFoot(item, rowTime(item) + receiptHtml)}
            </div>
          </div>
        `;
  }
  const commentaryClass = item.phase === "commentary" ? " commentary" : "";
  const time = rowTime(item);
  // An error with no prose is one line, so the time goes on it.
  const isBareError = Boolean(item.apiError) && !item.body?.trim();
  const errorNotice = item.apiError
    ? renderApiErrorBlock(item.apiError, item.body, recovered, `api-error:${item.id}`, isBareError ? time : "")
    : "";
  const goalEndHtml = item.goalEnd
    ? `<div class="goal-end ${escapeHtml(item.goalEnd.outcome)}" data-testid="session-goal-end"><span class="goal-end-rule"></span><span class="goal-end-glyph">${item.goalEnd.outcome === "complete" ? "◉" : "◌"}</span><span class="goal-end-text">${escapeHtml(item.goalEnd.text)}</span><span class="goal-end-rule"></span></div>`
    : "";
  return `
        <article class="row message assistant${commentaryClass}" data-message-index="${index}">
          ${isBareError ? "" : time}
          <div class="message-content">${body}</div>
          ${media}
          ${expand}
          ${errorNotice}
          ${goalEndHtml}
          ${messageFoot(item)}
        </article>
      `;
}

/** A send's static receipt mark; the same shapes the web transcript draws. */
function receiptMarkHtml(kind: ReceiptMarkKind): string {
  const label = RECEIPT_MARK_LABEL[kind];
  return `<span class="receipt ${kind}" role="img" aria-label="${label}" data-receipt="${kind}">${receiptMarkSvg(kind)}</span>`;
}

const DATA_IMAGE_URL = /^data:image\/(?:jpeg|png|webp|gif);base64,[A-Za-z0-9+/=]+$/;

export function submitted(item: TranscriptItem): string {
  // The picture the phone is sending, drawn the way the transcript echo will
  // draw it, so the row does not change shape when the echo lands.
  const list = item.attachments || [];
  const thumbs = list
    .map((attachment) => attachment.thumbDataUrl)
    .filter((url): url is string => typeof url === "string" &&
      (DATA_IMAGE_URL.test(url) || /^lh-media:\/\/server\/api\/sessions\/[\w-]+\/input-attachments\/[\w-]+\/\d+$/.test(url)))
    .map((url) => `<span class="attached-thumb"><img src="${escapeHtml(url)}" alt="Attached image" data-fallback="${FALLBACK_ATTACHMENT}"></span>`)
    .join("");
  const unshown = list.length - (thumbs.match(/<img /g) || []).length;
  const chip =
    unshown > 0
      ? `<div class="attached-chip" data-testid="session-submitted-attachments">${unshown === 1 ? "1 image attached" : `${unshown} images attached`}</div>`
      : "";
  const attachments = thumbs
    ? `<div class="attached-thumbs" data-testid="session-submitted-thumbs">${thumbs}</div>${chip}`
    : chip;
  const id = escapeHtml(item.id);
  // The same actions, under the same names, as the web transcript row. A send
  // that may have reached the agent is hidden, never discarded or retried; one
  // that never reached Longhouse can be retried under its own request id, and
  // a failure the provider reported before reading it (`canRetry`, e.g. a
  // signed-out agent) is retried by the app as a new request.
  const button = (action: keyof typeof SUBMITTED_ACTIONS, label: string) =>
    `<button type="button" data-submitted-action="${action}" data-client-request-id="${id}">${label}</button>`;
  const buttons =
    item.status === "noAnswer"
      ? [button("edit", "Edit"), button("discard", "Hide")]
      : item.status === "notSent"
        ? [button("retry", "Retry"), button("edit", "Edit"), button("discard", "Discard")]
        : item.status === "failed" && item.canRetry === true
          ? [button("retry", "Retry"), button("edit", "Edit"), button("discard", "Discard")]
          : item.status === "failed" || item.status === "needsUserDecision"
            ? [button("edit", "Edit"), button("discard", "Discard")]
            : item.canDeliverNow === true
              ? [button("deliver", "Stop and send now")]
              : [];
  const actions = buttons.length > 0 ? `<div class="submitted-actions">${buttons.join("")}</div>` : "";
  const cmd = item.command;
  const submittedBubble = cmd
    ? `<span class="cmd-chip${cmd.tone === "warn" ? " warn" : cmd.tone === "bad" ? " bad" : ""}" data-testid="session-command-chip">${escapeHtml(cmd.token)}</span>${cmd.bodyAfterToken ? escapeHtml(cmd.bodyAfterToken) : ""}`
    : escapeHtml(item.body || "");
  const submittedStatusTone = cmd ? ` cmd-receipt ${escapeHtml(cmd.tone)}` : "";
  // A slash command keeps its own receipt line; any other send draws its mark
  // and words only for an exception ("Waiting for cinder", "Not delivered").
  const mark = !cmd && isReceiptMarkKind(item.receipt) ? receiptMarkHtml(item.receipt) : "";
  return `
        <div class="row message user submitted ${escapeHtml(item.status || "")}">
          <div>
            <div class="bubble">${submittedBubble}</div>
            ${attachments}
            ${messageFoot(item, `${rowTime(item)}<div class="submitted-status${submittedStatusTone}">${mark}${escapeHtml(cmd?.label || item.subtitle || "")}</div>`)}
            ${actions}
          </div>
        </div>
      `;
}

const SUBMITTED_ACTIONS = {
  edit: "editSubmitted",
  discard: "discardSubmitted",
  retry: "retrySubmitted",
  deliver: "deliverSubmitted",
} as const;

export function attachSubmittedInputHandlers(scope: ParentNode = document): void {
  for (const button of scope.querySelectorAll("[data-submitted-action]")) {
    button.addEventListener("click", () => {
      const clientRequestId = button.getAttribute("data-client-request-id");
      const type = SUBMITTED_ACTIONS[button.getAttribute("data-submitted-action") as keyof typeof SUBMITTED_ACTIONS];
      if (!clientRequestId || !type) return;
      postToNative({ type, clientRequestId });
    });
  }
}

export function action(item: TranscriptItem): string {
  const subtitle = item.subtitle ? `<span>${escapeHtml(item.subtitle)}</span>` : "";
  return `
        <div class="row action">
          <span class="action-rule"></span>
          <span class="action-title">${escapeHtml(item.title || "Session action")}</span>
          ${subtitle}
          ${rowTime(item)}
        </div>
      `;
}

export function seam(item: TranscriptItem): string {
  const subtitle = item.subtitle ? `<span class="compaction-detail">${escapeHtml(item.subtitle)}</span>` : "";
  return `
        <div class="row action compaction seam" data-testid="session-continuation-seam">
          <span class="action-rule"></span>
          <span class="action-title">${escapeHtml(item.title || "Continued")}</span>
          ${subtitle}
          ${rowTime(item)}
        </div>
      `;
}

/// The row arrives described (presentTranscript's describeCompaction): title,
/// the provider's numbers as the subtitle, and the summary the agent resumed
/// from as the body, which opens behind a tap.
export function compaction(item: TranscriptItem): string {
  const subtitle = item.subtitle ? `<span class="compaction-detail">${escapeHtml(item.subtitle)}</span>` : "";
  const summary = item.body
    ? `<details class="compaction-summary" data-testid="session-compaction-summary" data-open-key="${escapeHtml(item.id)}">
          <summary>Summary the agent continued from</summary>
          <div class="details-body">${markdownToHtml(item.body)}</div>
        </details>`
    : "";
  return `
        <div class="row action compaction" data-testid="session-compaction-boundary">
          <span class="action-rule"></span>
          <span class="action-title">${escapeHtml(item.title || "Context compacted")}</span>
          ${subtitle}
          ${rowTime(item)}
        </div>
        ${summary}
      `;
}

/// A background job's notice, as a tool-shaped row: the header is the title,
/// the first line of output the hint, the full text behind a tap. A notice
/// that is only its header has nothing to open, so it is a plain row.
/// Longhouse's own notice (origin "longhouse", e.g. a Stop's close receipt) is
/// short server-authored prose whose last sentence may be the point, so it is
/// shown whole, as the web timeline shows it.
/// One background task's notices as one row: "Monitor · name · 33 events ·
/// 17:48–18:01" with its newest line, opening to every event. Each multi-line
/// event opens on its own; both keep their open state as new events arrive.
function taskStreamRow(item: TranscriptItem): string {
  const stream = item.taskStream!;
  const status = stream.status ? ` status-${escapeHtml(stream.status)}` : "";
  const kind = stream.kind ? `<span class="task-stream-kind">${escapeHtml(stream.kind)}</span>` : "";
  const count = `${stream.count} ${stream.count === 1 ? "event" : "events"}`;
  const latest = stream.latest ? `<div class="task-stream-latest">${escapeHtml(stream.latest)}</div>` : "";
  const omitted = stream.omitted > 0
    ? `<li class="task-stream-omitted">${stream.omitted} earlier ${stream.omitted === 1 ? "entry" : "entries"} on the web</li>`
    : "";
  const entries = stream.entries
    .map((entry) => {
      const repeat = entry.repeat > 1 ? `<span class="task-stream-repeat">×${entry.repeat}</span>` : "";
      const time = `<span class="task-stream-time">${escapeHtml(entry.time)}</span>`;
      if (!entry.body) {
        return `<li class="task-stream-event">${time}<span class="task-stream-line">${escapeHtml(entry.line)}</span>${repeat}</li>`;
      }
      return `<li class="task-stream-event"><details data-open-key="${escapeHtml(`${item.id}:${entry.id}`)}"><summary>${time}<span class="task-stream-line">${escapeHtml(entry.line)}</span>${repeat}</summary><pre><code>${escapeHtml(entry.body)}</code></pre></details></li>`;
    })
    .join("");
  return `
        <details class="tool row notice task-notice task-stream" data-testid="session-task-stream" data-open-key="${escapeHtml(item.id)}">
          <summary><span class="task-notice-dot${status}" aria-hidden="true"></span>${kind}<span class="tool-title">${escapeHtml(stream.label)}</span><span class="tool-subtitle">${escapeHtml(count)} · ${escapeHtml(stream.range)}</span>${latest}</summary>
          <div class="details-body"><ol class="task-stream-events">${omitted}${entries}</ol></div>
        </details>
      `;
}

/// agy's stop notices after a turn that finished with nothing running: quiet,
/// no status dot, one tap from the raw messages.
function routineNoticeRow(item: TranscriptItem): string {
  const bodies = item.routineNotices ?? [];
  const count = bodies.length;
  const noun = count === 1 ? "notice" : "notices";
  const raw = bodies.map((body) => `<pre><code>${escapeHtml(body)}</code></pre>`).join("");
  return `
        <details class="tool row notice routine-notice" data-testid="session-routine-notices" data-open-key="${escapeHtml(item.id)}">
          <summary><span class="tool-title">System messages</span><span class="tool-subtitle">${count} ${noun} · agy restarted between turns</span>${rowTime(item)}</summary>
          <div class="details-body">${raw}</div>
        </details>
      `;
}

export function providerNotification(item: TranscriptItem, recovered = false): string {
  if (item.routineNotices && item.routineNotices.length > 0) return routineNoticeRow(item);
  if (item.taskStream) return taskStreamRow(item);
  const time = rowTime(item);
  if (item.taskNotification) {
    const summary = summarizeTaskNotification(item.taskNotification, item.body);
    const statusDot = summary.status
      ? `<span class="task-notice-dot status-${escapeHtml(summary.status)}" aria-label="${escapeHtml(summary.status)}"></span>`
      : "";
    const meta = summary.meta ? `<span class="tool-subtitle">${escapeHtml(summary.meta)}</span>` : "";
    const note = summary.note ? `<span class="task-notice-note">${escapeHtml(summary.note)}</span>` : "";
    const kindChip = summary.kind ? `<span class="task-stream-kind">${escapeHtml(summary.kind)}</span>` : "";
    if (!summary.result) {
      return `
        <div class="tool row notice static task-notice" data-testid="session-task-notification">
          <div class="tool-head">${statusDot}${kindChip}<span class="tool-title">${escapeHtml(summary.title)}</span>${meta}${note}${time}</div>
        </div>
      `;
    }
    return `
        <details class="tool row notice task-notice" data-testid="session-task-notification" data-open-key="${escapeHtml(item.id)}">
          <summary>${statusDot}${kindChip}<span class="tool-title">${escapeHtml(summary.title)}</span>${meta}${note}${time}</summary>
          <div class="details-body"><pre><code>${escapeHtml(summary.result)}</code></pre></div>
        </details>
      `;
  }
  if (typeof item.waitingBackgroundAgents === "number") {
    const count = Math.max(0, Math.round(item.waitingBackgroundAgents));
    const unit = count === 1 ? "agent" : "agents";
    return `
        <div class="tool row notice static waiting-agents" data-testid="session-waiting-background-agents">
          <div class="tool-head"><span class="task-notice-dot status-waiting" aria-hidden="true"></span><span class="tool-title">Waiting for ${count} background ${unit} to finish</span>${time}</div>
        </div>
      `;
  }
  if (item.apiError) {
    return renderApiErrorBlock(item.apiError, item.body, recovered, `api-error:${item.id}`, time);
  }
  const wakeAttribute = item.wake ? ' data-wake="true"' : "";
  if (item.origin === "longhouse") {
    return `
        <div class="tool row notice static" data-testid="session-provider-notification" data-origin="longhouse"${wakeAttribute}>
          <div class="tool-head"><span class="tool-title">${escapeHtml((item.body || "").trim())}</span>${time}</div>
        </div>
      `;
  }
  const { title, hint, body } = summarizeProviderNotice(item.body);
  if (body === null) {
    return `
        <div class="tool row notice static" data-testid="session-provider-notification"${wakeAttribute}>
          <div class="tool-head"><span class="tool-title">${escapeHtml(title)}</span>${time}</div>
        </div>
      `;
  }
  return `
        <details class="tool row notice" data-testid="session-provider-notification"${wakeAttribute} data-open-key="${escapeHtml(item.id)}">
          <summary>
            <span class="tool-title">${escapeHtml(title)}</span>
            <span class="tool-subtitle">${escapeHtml(hint || "")}</span>
            ${time}
          </summary>
          <div class="details-body"><pre><code>${escapeHtml(body)}</code></pre></div>
        </details>
      `;
}

/// A provider's reasoning summary. For a model that never writes prose between
/// tool calls (Gemini through OMP) this is the only narration, so it leads its
/// step as readable text clamped to three lines; a tap opens the whole thought.
export function reasoning(item: TranscriptItem): string {
  if (item.reasoningWithheld) {
    return `
        <div class="reasoning row reasoning-withheld" data-testid="session-reasoning-withheld">
          <span class="reasoning-withheld-label">Reasoning withheld</span>
          ${rowTime(item)}
        </div>
      `;
  }
  const text = item.body || "";
  const prose = escapeHtml(thoughtProse(text) || "No reasoning details");
  return `
        <details class="reasoning row" data-testid="session-reasoning" data-open-key="${escapeHtml(item.id)}">
          <summary><span class="reasoning-prose">${prose}</span>${rowTime(item)}</summary>
          <div class="details-body message-content">${markdownToHtml(text)}</div>
        </details>
      `;
}

export function renderItemBody(item: TranscriptItem, index: number, recovered = false): string {
  if (item.kind === "message") return message(item, index, recovered);
  if (item.kind === "submitted") return submitted(item);
  if (item.kind === "action") return action(item);
  if (item.kind === "seam") return seam(item);
  if (item.kind === "compaction") return compaction(item);
  if (item.kind === "providerNotification") return providerNotification(item, recovered);
  if (item.kind === "reasoning") return reasoning(item);
  if (item.kind === "question") return question(item);
  if (item.kind === "tool") return toolDetails(item);
  if (item.kind === "activityGroup") return activityGroup(item);
  if (item.kind === "steps") return stepsRow(item);
  if (item.kind === "live") return liveLine(item);
  return "";
}

export function renderItem(item: TranscriptItem, index: number, recovered = false): string {
  const html = renderItemBody(item, index, recovered);
  if (!html || !item.turnEnd) return html;
  const template = document.createElement("template");
  template.innerHTML = html.trim();
  const root = template.content.firstElementChild;
  if (!root) return html;
  const isPending = item.turnEnd.tone === "pending";
  const isError = item.turnEnd.tone === "error";
  const isStopped = item.turnEnd.tone === "stopped";
  const prefix = isPending
    ? '<span class="turn-end-dot" aria-hidden="true"></span>'
    : isError || isStopped
      ? "× "
      : "✻ ";
  const parts = [item.turnEnd.label, item.turnEnd.doneAt]
    .filter((part): part is string => Boolean(part && part.trim()))
    .map((part) => escapeHtml(part));
  const toneClass = isPending
    ? " turn-end--pending"
    : isError
      ? " turn-end--error"
      : isStopped
        ? " turn-end--stopped"
        : "";
  const details = item.turnEnd.details;
  const body = details?.length
    ? `<details><summary>${parts.join(" · ")}</summary>${details.map(line => `<div>${escapeHtml(line)}</div>`).join("")}</details>`
    : prefix + parts.join(" · ");
  const turnEndHtml = `<div class="turn-end${toneClass}" data-testid="session-turn-end">${body}</div>`;
  // Never bury .turn-end inside <details>, otherwise a collapsed tool or
  // reasoning row hides the turn duration footer. Multi-root items also emit
  // .turn-end as a trailing sibling node (supported by reconcile.ts).
  if (root.tagName === "DETAILS" || template.content.children.length > 1) {
    const footerTemplate = document.createElement("template");
    footerTemplate.innerHTML = turnEndHtml;
    template.content.appendChild(footerTemplate.content);
  } else {
    (root.querySelector(":scope > .message-foot") ?? root).insertAdjacentHTML("beforeend", turnEndHtml);
  }
  return template.innerHTML;
}
