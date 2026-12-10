import { memo, useState } from "react";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";
import { RelativeTime } from "@/shared/ui/RelativeTime";
import { useHeartbeat } from "@/shared/hooks/useHeartbeat";
import type { TimelineItem } from "@/shared/session/model";
import {
  formatTime,
  getTimelineMessagePreview,
  inputAttachmentUrls,
  isOutsideActiveContext,
  messagePhase,
  summarizeApiError,
  withoutImageTokenLines,
} from "@/shared/session/model";
import { MarkdownBody } from "../MarkdownBody";
import { PlainTextBody } from "../PlainTextBody";
import { OUTBOX_STATE_LABEL, type OutboxEntry } from "../OutboxRow";
import { localSendPreviews } from "../chat/sendPreviews";
import { AttachedImages, MediaStrip, mediaRefsForEvents, SendAttachments } from "./TimelineMedia";
import { TurnEndRow } from "./TimelineStructuralRows";

const MESSAGE_COLLAPSE_LINE_LIMIT = 600;
const MESSAGE_PREVIEW_HEAD_LINES = 220;
const MESSAGE_PREVIEW_TAIL_LINES = 80;

function messageLineCount(text: string): number {
  return text === "" ? 0 : text.split("\n").length;
}

function hiddenLineMarker(hiddenLines: number): string {
  return `... ${hiddenLines.toLocaleString()} line${hiddenLines === 1 ? "" : "s"} hidden ...`;
}

/** Build a line-count based sandwich preview. This keeps the start and end of
 *  dump-sized messages visible, so final conclusions and error lines are not
 *  hidden behind expansion. */
function truncateMarkdown(text: string, balanceFences = true): string {
  const lines = text.split("\n");
  if (lines.length <= MESSAGE_COLLAPSE_LINE_LIMIT) return text;

  const tailCount = Math.min(MESSAGE_PREVIEW_TAIL_LINES, Math.max(0, lines.length - MESSAGE_PREVIEW_HEAD_LINES));
  let headCut = Math.min(MESSAGE_PREVIEW_HEAD_LINES, lines.length - tailCount);
  const tailStart = lines.length - tailCount;

  if (balanceFences) {
    // Count fences (``` or ~~~) in the head; if odd, we're inside a fence.
    // Drop back to before the opening fence so the omitted marker and tail
    // remain prose instead of being rendered as part of a code block.
    const isFence = (line: string) => /^\s*(```|~~~)/.test(line);
    let fences = 0;
    for (let i = 0; i < headCut; i++) {
      if (isFence(lines[i])) fences++;
    }
    if (fences % 2 === 1) {
      for (let i = headCut - 1; i >= 0; i--) {
        if (isFence(lines[i])) {
          headCut = i;
          break;
        }
      }
    }
  }

  const hiddenLines = Math.max(0, tailStart - headCut);
  return [
    ...lines.slice(0, headCut),
    "",
    hiddenLineMarker(hiddenLines),
    "",
    ...lines.slice(tailStart),
  ].join("\n");
}

/**
 * A transcript message. A user's send in flight renders through this same
 * component (`send` set, a stand-in event built from the outbox entry) under
 * the same React key its transcript echo will get, so the echo fills in the
 * row the user is already looking at instead of replacing it.
 */
export const MessageRow = memo(function MessageRow({
  event,
  renderMedia,
  provider,
  send = null,
  viaLonghouse = false,
  apiErrorRecovered = false,
}: {
  event: Extract<TimelineItem, { kind: "message" }>["event"];
  renderMedia: boolean;
  provider: string | null;
  /** Delivery state of a send the transcript has not echoed yet. */
  send?: OutboxEntry | null;
  /** The row echoes a Longhouse send the server did not stamp with its origin. */
  viaLonghouse?: boolean;
  apiErrorRecovered?: boolean;
}) {
  const isUser = event.role === "user";
  const imageCount = (isUser && event.input_origin?.attachment_count) || 0;
  const mediaRefs = renderMedia ? mediaRefsForEvents(event) : [];
  // A provider that records the image in its own transcript (OMP, Codex)
  // gives the row a durable media copy; Longhouse's upload link is then the
  // same image a second time, so it is drawn only when no media copy exists.
  const hasMediaCopy = mediaRefs.some((ref) => ref.media_state === "present");
  const servedAttachmentUrls = isUser && !hasMediaCopy ? inputAttachmentUrls(event.input_origin) : [];
  // This page's own send: keep drawing the bytes it already showed, so the
  // picture does not blank and reload when the echo replaces the send row.
  const localAttachmentUrls = localSendPreviews(event.input_origin?.client_request_id);
  const attachmentUrls =
    servedAttachmentUrls.length > 0 && localAttachmentUrls && localAttachmentUrls.length >= servedAttachmentUrls.length
      ? localAttachmentUrls.slice(0, servedAttachmentUrls.length)
      : servedAttachmentUrls;
  // A send of images alone has no words of its own to show.
  const basePreview = imageCount > 0 ? (event.content_text ?? "").trim() : getTimelineMessagePreview(event);
  const showsImages = mediaRefs.length > 0 || attachmentUrls.length > 0;
  const preview = isUser && showsImages ? withoutImageTokenLines(basePreview) : basePreview;
  const outside = isOutsideActiveContext(event);
  const isAssistant = event.role === "assistant";
  // A row that sorts after its own time (an Antigravity mid-turn steer) shows the time the provider stamped.
  const shownAt = event.item?.provider_time ?? event.timestamp;
  const isLonghouseAuthored =
    event.input_origin?.authored_via === "longhouse" || viaLonghouse || Boolean(send);
  const isLong = messageLineCount(preview) > MESSAGE_COLLAPSE_LINE_LIMIT;
  const [expanded, setExpanded] = useState(false);
  useHeartbeat(send?.state === "sending");
  const visible = isLong && !expanded
    ? truncateMarkdown(preview, isAssistant)
    : preview;

  const resolvedPhase = messagePhase(event) ?? undefined;
  const isCommentary = resolvedPhase === "commentary";
  const inlineApiError = event.api_error ? summarizeApiError(event.api_error, null) : null;

  return (
    <div
      id={send ? undefined : `event-${event.id}`}
      data-testid={send ? "session-outbox-row" : "session-timeline-row"}
      data-row-kind="message"
      data-message-role={event.role}
      data-outbox-state={send?.state}
      aria-busy={send?.state === "sending" || undefined}
      data-message-phase={resolvedPhase}
      className={`tl-msg tl-msg--${event.role}${send ? ` tl-msg--outbox tl-msg--outbox-${send.state}` : ""}${isCommentary ? " tl-msg--commentary" : ""}`}
    >
      {isUser ? (
        <div className="tl-msg__head tl-msg__head--ask">
          <span className="tl-msg__node" aria-hidden="true">
            <span className="tl-msg__node-ring" />
          </span>
        </div>
      ) : isAssistant && !outside ? (
        <div className="tl-msg__head tl-msg__head--aside">
          <span className="tl-msg__node" aria-hidden="true">
            <ProviderGlyph provider={provider} size={18} style={{ borderRadius: 999 }} />
          </span>
        </div>
      ) : (
        <div className="tl-msg__head">
          {isAssistant ? (
            <span className="tl-msg__node" aria-hidden="true">
              <ProviderGlyph provider={provider} size={18} style={{ borderRadius: 999 }} />
            </span>
          ) : null}
          <span
            className="tl-msg__time"
            {...{ elementtiming: "longhouse-session-timeline-row" }}
          >
            {isAssistant ? "" : `${event.role} · `}
            {formatTime(shownAt)}
          </span>
          {outside ? (
            <span className="tl-chip tl-chip--warning">outside active context</span>
          ) : null}
        </div>
      )}
      {send?.warning ? (
        <div className="tl-msg__outbox-warning" role="note">
          {send.warning}
        </div>
      ) : null}
      <div className="tl-msg__body">
        {isAssistant && !outside ? (
          <span className="tl-msg__time tl-msg__time--aside" {...{ elementtiming: "longhouse-session-timeline-row" }}>
            <RelativeTime iso={shownAt} testId="session-reply-time" />
          </span>
        ) : null}
        {isAssistant ? (
          <MarkdownBody content={visible} />
        ) : (
          <PlainTextBody content={visible} />
        )}
        {isUser && !hasMediaCopy && (attachmentUrls.length > 0 || imageCount > 0) ? (
          <AttachedImages urls={attachmentUrls} count={Math.max(imageCount, attachmentUrls.length)} />
        ) : null}
        {send?.attachments && send.attachments.length > 0 ? (
          <SendAttachments attachments={send.attachments} />
        ) : null}
        <MediaStrip mediaRefs={mediaRefs} />
        {isLong ? (
          <button
            type="button"
            className="tl-msg__expand"
            aria-expanded={expanded}
            onClick={(e) => {
              e.stopPropagation();
              setExpanded((v) => !v);
            }}
          >
            {expanded ? "Collapse message" : "Show full message"}
          </button>
        ) : null}
      </div>
      {isUser ? (
        <div className="tl-msg__meta" {...{ elementtiming: "longhouse-session-timeline-row" }}>
          {send ? (
            <span className="tl-msg__outbox-status" role="status">
              {OUTBOX_STATE_LABEL[send.state]}
              {send.detail ? (
                <span className="tl-msg__outbox-detail">: {send.detail}</span>
              ) : null}
            </span>
          ) : null}
          {send?.actions?.map((action) => (
            <button
              key={action.label}
              type="button"
              className="tl-msg__outbox-action"
              onClick={action.onClick}
              disabled={action.disabled}
            >
              {action.label}
            </button>
          ))}
          <RelativeTime iso={shownAt} className="tl-msg__ago" testId="session-ask-time" />
          {isLonghouseAuthored ? (
            <span className="tl-msg__origin" aria-label="Sent via Longhouse" data-testid="session-input-origin-longhouse">
              via Longhouse
            </span>
          ) : null}
          {outside ? (
            <span className="tl-chip tl-chip--warning">outside active context</span>
          ) : null}
        </div>
      ) : null}
      {inlineApiError ? (
        <div
          className={`tl-api-error tl-api-error--inline${apiErrorRecovered ? " tl-api-error--recovered" : ""}`}
          data-testid="session-api-error-notice"
        >
          {inlineApiError.badge ? <span className="tl-api-error__badge">{inlineApiError.badge}</span> : null}
          <span className="tl-api-error__title">{inlineApiError.title}</span>
        </div>
      ) : null}
      <TurnEndRow turnEnd={event.turn_end} />
    </div>
  );
});
