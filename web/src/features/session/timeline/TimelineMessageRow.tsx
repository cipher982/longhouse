import { messagePreview } from "@/shared/session/model/messagePreview";
import { memo, useState } from "react";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";
import { RelativeTime } from "@/shared/ui/RelativeTime";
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
import { isLivePreviewEvent } from "@/shared/session/model/timelineModel";
import {
  describeCommandReceipt,
  stripGoalEndMarkers,
} from "@/shared/session/slashCommands";
import { MarkdownBody } from "../MarkdownBody";
import { PlainTextBody } from "../PlainTextBody";
import { OUTBOX_RECEIPT_MARK, OUTBOX_STATE_LABEL, type OutboxEntry } from "../OutboxRow";
import { localSendPreviews } from "../chat/sendPreviews";
import { AttachedImages, MediaStrip, mediaRefsForEvents, SendAttachments } from "./TimelineMedia";
import { GoalEndRow, TurnEndRow, type GoalEndSummary } from "./TimelineStructuralRows";
import { ReceiptMark } from "./ReceiptMark";
import { CopyMessageButton } from "./CopyMessageButton";
import { useHeartbeat } from "@/shared/hooks/useHeartbeat";

const AUTOMATED_ENVELOPE_RE =
  /^<automated\s+source="([A-Za-z0-9._:/-]{1,64})">\r?\n?([\s\S]*?)\r?\n?<\/automated>$/;

function parseAutomatedEnvelope(text: string): { source: string; body: string } | null {
  const match = AUTOMATED_ENVELOPE_RE.exec(text.trim());
  if (!match) return null;
  return { source: match[1], body: match[2] };
}

/** The words beside a send's mark: none on the happy path, else the state's
 * own (or the entry's), then the detail. A detail alone reads as a sentence. */
function sendStatusWords(send: OutboxEntry): { label: string; detail: string | null } {
  const label = send.label ?? OUTBOX_STATE_LABEL[send.state];
  if (!send.detail) return { label, detail: null };
  if (label) return { label, detail: `: ${send.detail}` };
  return { label: "", detail: send.detail.charAt(0).toUpperCase() + send.detail.slice(1) };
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
  goalEndSummary = null,
}: {
  event: Extract<TimelineItem, { kind: "message" }>["event"];
  renderMedia: boolean;
  provider: string | null;
  /** Delivery state of a send the transcript has not echoed yet. */
  send?: OutboxEntry | null;
  /** The row echoes a Longhouse send the server did not stamp with its origin. */
  viaLonghouse?: boolean;
  apiErrorRecovered?: boolean;
  goalEndSummary?: GoalEndSummary | null;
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
  const hasImages = imageCount > 0 || Boolean(send?.attachments?.length);
  const basePreview = hasImages ? (event.content_text ?? "").trim() : getTimelineMessagePreview(event);
  const showsImages = mediaRefs.length > 0 || attachmentUrls.length > 0;
  const preview = isUser && showsImages ? withoutImageTokenLines(basePreview) : basePreview;
  const automated = isUser ? parseAutomatedEnvelope(preview) : null;
  const displayPreview = automated ? automated.body : preview;
  const outside = isOutsideActiveContext(event);
  const isAssistant = event.role === "assistant";
  // A row that sorts after its own time (an Antigravity mid-turn steer) shows the time the provider stamped.
  const shownAt = event.item?.provider_time ?? event.timestamp;
  const isLonghouseAuthored =
    event.input_origin?.authored_via === "longhouse" || viaLonghouse || Boolean(send);
  const short = messagePreview(displayPreview);
  const isLong = short !== displayPreview;
  const [expanded, setExpanded] = useState(false);
  const rawVisible = expanded ? displayPreview : short;
  const visible = isAssistant && event.item?.goal_end ? stripGoalEndMarkers(rawVisible) : rawVisible;

  // A reply still streaming has no whole message to copy yet.
  const copyText =
    !event.content_text?.trim() || (!send && isLivePreviewEvent(event))
      ? ""
      : isAssistant && event.item?.goal_end
        ? stripGoalEndMarkers(displayPreview)
        : displayPreview;
  const copyButton = copyText.trim() ? <CopyMessageButton text={copyText} /> : null;

  const commandReceipt = isUser
    ? describeCommandReceipt({
        text: visible,
        provider,
        itemCommand: event.item?.command ?? null,
        sendState: send?.state ?? null,
        sendDetail: send?.detail ?? null,
        sendCommandReply:
          send?.commandReply ?? event.input_origin?.command ?? null,
        isLonghouseAuthored,
        timestamp: shownAt,
      })
    : null;

  const Body = isAssistant ? MarkdownBody : PlainTextBody;
  const resolvedPhase = messagePhase(event) ?? undefined;
  const isCommentary = resolvedPhase === "commentary";
  const inlineApiError = event.api_error ? summarizeApiError(event.api_error, null) : null;

  const renderMessageContent = () => {
    if (commandReceipt) {
      const chipTone =
        commandReceipt.tone === "warn"
          ? " tl-cmd-chip--warn"
          : commandReceipt.tone === "bad"
            ? " tl-cmd-chip--bad"
            : "";
      return (
        <div className="tl-msg__cmd-body">
          <span
            className={`tl-cmd-chip${chipTone}`}
            data-testid="session-command-chip"
            data-command-name={commandReceipt.name}
          >
            {commandReceipt.token}
          </span>
          {commandReceipt.bodyAfterToken ? (
            <PlainTextBody content={commandReceipt.bodyAfterToken} />
          ) : null}
        </div>
      );
    }
    return <Body content={visible} />;
  };

  useHeartbeat(send?.state === "steering");

  return (
    <div
      id={send ? undefined : `event-${event.id}`}
      data-testid={send ? "session-outbox-row" : "session-timeline-row"}
      data-row-kind="message"
      data-message-role={event.role}
      data-automated-source={automated?.source}
      data-outbox-state={send?.state}
      aria-busy={send?.state === "sending" || undefined}
      data-message-phase={resolvedPhase}
      className={`tl-msg tl-msg--${event.role}${automated ? " tl-msg--automated" : ""}${send ? ` tl-msg--outbox tl-msg--outbox-${send.state}` : ""}${isCommentary ? " tl-msg--commentary" : ""}`}
    >
      {automated ? (
        <div className="tl-msg__head tl-msg__head--automated">
          <span
            className="tl-chip tl-chip--automated"
            data-testid="session-automated-origin"
          >
            Automated · {automated.source}
          </span>
        </div>
      ) : isUser ? (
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
        {isLong && !expanded ? (
          <div className="tl-msg__preview">
            {renderMessageContent()}
          </div>
        ) : (
          renderMessageContent()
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
      {isUser ? null : copyButton}
      {isUser ? (
        <div className="tl-msg__meta" {...{ elementtiming: "longhouse-session-timeline-row" }}>
          {send && !commandReceipt?.label ? (
            <span className="tl-msg__outbox-status" role="status">
              <ReceiptMark kind={OUTBOX_RECEIPT_MARK[send.state]} />
              {sendStatusWords(send).label}
              {send.detail ? (
                <span className="tl-msg__outbox-detail">{sendStatusWords(send).detail}</span>
              ) : null}
            </span>
          ) : !send && isLonghouseAuthored && !commandReceipt?.label ? (
            // In the transcript, so the agent has it: the same mark stays.
            <span className="tl-msg__receipt">
              <ReceiptMark kind="delivered" />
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
          {commandReceipt?.label ? (
            <span
              className={`tl-cmd-receipt tl-cmd-receipt--${commandReceipt.tone}${commandReceipt.popover ? " tl-cmd-receipt--has-tip" : ""}`}
              data-testid={isLonghouseAuthored ? "session-input-origin-longhouse" : "session-command-receipt"}
              data-command-receipt={commandReceipt.tone}
              tabIndex={commandReceipt.popover ? 0 : undefined}
              aria-label={commandReceipt.label}
            >
              {commandReceipt.spinner ? (
                <span className="tl-cmd-receipt__spin" aria-hidden="true" />
              ) : commandReceipt.dot ? (
                <span className="tl-cmd-receipt__dot" aria-hidden="true" />
              ) : null}
              <span className="tl-cmd-receipt__label">{commandReceipt.label}</span>
              {commandReceipt.popover ? (
                <span className="tl-cmd-tip" role="tooltip" data-testid="session-command-tooltip">
                  <strong className="tl-cmd-tip__title">{commandReceipt.popover.title}</strong>
                  {commandReceipt.popover.description ? (
                    <span className="tl-cmd-tip__desc">
                      &ldquo;{commandReceipt.popover.description}&rdquo;
                    </span>
                  ) : null}
                  <span className="tl-cmd-tip__src">{commandReceipt.popover.source}</span>
                </span>
              ) : null}
            </span>
          ) : isLonghouseAuthored && !automated ? (
            <span className="tl-msg__origin" aria-label="Sent via Longhouse" data-testid="session-input-origin-longhouse">
              via Longhouse
            </span>
          ) : null}
          {outside ? (
            <span className="tl-chip tl-chip--warning">outside active context</span>
          ) : null}
          {copyButton}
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
      <GoalEndRow goalEnd={event.item?.goal_end} summary={goalEndSummary} />
      <TurnEndRow turnEnd={event.turn_end} />
    </div>
  );
});
