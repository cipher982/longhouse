import type { ReactNode } from "react";
import { Button } from "@/shared/ui";

export function StopInterruptButton({
  isInterrupting,
  interruptActionLabel,
  parkedBackgroundWork,
  onInterrupt,
}: {
  isInterrupting: boolean;
  interruptActionLabel: string;
  parkedBackgroundWork: boolean;
  onInterrupt: () => void;
}) {
  return (
    <Button
      type="button"
      variant="danger"
      size="sm"
      className="session-chat-btn session-chat-btn--stop"
      aria-label={isInterrupting ? "Stopping" : interruptActionLabel}
      title={parkedBackgroundWork ? "Stop background work owned by this provider" : "Interrupt the active turn"}
      onClick={onInterrupt}
      disabled={isInterrupting}
      data-testid="session-chat-interrupt"
    >
      <svg
        className="session-chat-action-icon"
        width="16"
        height="16"
        viewBox="0 0 18 18"
        aria-hidden="true"
      >
        <rect
          x="5"
          y="5"
          width="8"
          height="8"
          rx="1"
          fill="currentColor"
        />
      </svg>
      <span className="session-chat-action-label">
        {isInterrupting ? "Stopping" : interruptActionLabel}
      </span>
    </Button>
  );
}

export function ComposerActions({
  isMobileComposer,
  parkedBackgroundWork,
  stopInterruptButton,
  canSteerNow,
  canFollowUpNow,
  isComposerDisabled,
  hasDraftOrAttachments,
  hasComposerContent,
  isSubmitting,
  isSendBlocked,
  isCompressing,
  submitButtonLabel,
  composerDisabledReason,
  isSendLocked,
  turnNoticeText,
  onSecondaryFollowUp,
}: {
  isMobileComposer: boolean;
  parkedBackgroundWork: boolean;
  stopInterruptButton: ReactNode;
  canSteerNow: boolean;
  canFollowUpNow: boolean;
  isComposerDisabled: boolean;
  hasDraftOrAttachments: boolean;
  hasComposerContent: boolean;
  isSubmitting: boolean;
  isSendBlocked: boolean;
  isCompressing: boolean;
  submitButtonLabel: string;
  composerDisabledReason: string | null;
  isSendLocked: boolean;
  turnNoticeText: string | undefined;
  onSecondaryFollowUp: () => void;
}) {
  return (
    <>
      {parkedBackgroundWork || isMobileComposer ? null : stopInterruptButton}
      {canSteerNow && canFollowUpNow ? (
        <Button
          type="button"
          variant="secondary"
          size="sm"
          className="session-chat-btn session-chat-btn--follow-up"
          onClick={onSecondaryFollowUp}
          disabled={
            isComposerDisabled ||
            !hasDraftOrAttachments ||
            isSubmitting
          }
          aria-label="Follow up"
          title="Follow up after this turn (Tab)"
        >
          <span className="session-chat-action-label">Follow up</span>
          <kbd className="session-chat-key-hint" aria-hidden="true">
            Tab
          </kbd>
          <svg
            className="session-chat-action-icon"
            width="18"
            height="18"
            viewBox="0 0 18 18"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.4"
            aria-hidden="true"
          >
            <circle cx="9" cy="9" r="6" />
            <path d="M9 5v4l3 2" />
          </svg>
        </Button>
      ) : null}
      <Button
        type="submit"
        variant="primary"
        className="session-chat-btn session-chat-btn--send"
        aria-label={submitButtonLabel}
        size="sm"
        disabled={
          isComposerDisabled ||
          !hasComposerContent ||
          isSubmitting ||
          isSendBlocked ||
          isCompressing
        }
        title={
          composerDisabledReason ||
          (isSendLocked ? turnNoticeText : undefined)
        }
      >
        <span className="session-chat-action-label">
          {submitButtonLabel}
        </span>
        <svg
          className="session-chat-action-icon"
          width="18"
          height="18"
          viewBox="0 0 18 18"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.6"
          aria-hidden="true"
        >
          <path d="M9 14V4M4.5 8.5 9 4l4.5 4.5" />
        </svg>
      </Button>
    </>
  );
}
