import type { ReactNode } from "react";
import type { SessionContinuationTarget } from "@/shared/api/agents";
import { HOST_LINK_COPY } from "@/shared/hostLink/copy";
import type { ManagedLaunchSuggestion } from "@/shared/session/model";
import { Button } from "@/shared/ui";
import { ManagedLaunchHintCard } from "../ManagedLaunchHintCard";

export function ComposerTopAlerts({
  error,
  errorShownInTranscript,
  onDismissError,
  isManagedLocal,
  isStalled,
  isInterrupting,
  onInterrupt,
  isComposerDisabled,
  retainDockComposer,
  composerDisabledReason,
  hostUpdateQueued,
  providerSignInNotice,
}: {
  error: string | null;
  errorShownInTranscript: boolean;
  onDismissError: () => void;
  isManagedLocal: boolean;
  isStalled: boolean;
  isInterrupting: boolean;
  onInterrupt: () => void;
  isComposerDisabled: boolean;
  retainDockComposer: boolean;
  composerDisabledReason: string | null;
  hostUpdateQueued: boolean;
  /** The machine says the provider is signed out; warn, never block. */
  providerSignInNotice: string | null;
}) {
  return (
    <>
      {error && !errorShownInTranscript && (
        <div className="session-chat-error">
          <span>{error}</span>
          <button type="button" onClick={onDismissError}>
            Dismiss
          </button>
        </div>
      )}

      {isManagedLocal && isStalled ? (
        <div
          className="session-chat-stall-recovery"
          data-testid="session-chat-stall-recovery"
        >
          <div className="session-chat-stall-recovery__copy">
            <span className="session-chat-stall-recovery__title">
              Managed session appears stalled
            </span>
            <span className="session-chat-stall-recovery__detail">
              No progress has arrived from this managed session. Interrupt
              releases the current turn.
            </span>
          </div>
          <Button
            type="button"
            variant="secondary"
            size="sm"
            onClick={onInterrupt}
            disabled={isInterrupting}
          >
            {isInterrupting ? "Interrupting" : "Interrupt"}
          </Button>
        </div>
      ) : null}

      {isComposerDisabled && retainDockComposer ? (
        <p className="session-chat-control-note" role="status">
          {composerDisabledReason}
        </p>
      ) : null}

      {providerSignInNotice ? (
        <div
          className="session-chat-sign-in-notice"
          data-testid="session-chat-sign-in-notice"
          role="status"
        >
          {providerSignInNotice}
        </div>
      ) : null}

      {hostUpdateQueued ? (
        <div
          className="session-chat-host-link-queued"
          data-testid="session-chat-update-queued"
          role="status"
        >
          {HOST_LINK_COPY.sendQueued}
        </div>
      ) : null}
    </>
  );
}

export function ComposerUnavailableState({
  managedLaunchSuggestion,
  composerDisabledTitle,
  composerDisabledReason,
  composerDisabledAction,
  otherAvailableTargets,
  onSelectTarget,
}: {
  managedLaunchSuggestion: ManagedLaunchSuggestion | null;
  composerDisabledTitle: string | null;
  composerDisabledReason: string | null;
  composerDisabledAction?: ReactNode;
  otherAvailableTargets: SessionContinuationTarget[];
  onSelectTarget: (target: SessionContinuationTarget) => void;
}) {
  if (managedLaunchSuggestion) {
    return (
      <ManagedLaunchHintCard
        suggestion={managedLaunchSuggestion}
        testId="session-chat-managed-launch-hint"
      />
    );
  }
  return (
    <div
      className="session-chat-composer-unavailable"
      data-testid="session-chat-disabled-reason"
    >
      <span className="session-chat-composer-unavailable__title">
        {composerDisabledTitle || "Control unavailable"}
      </span>
      <span className="session-chat-composer-unavailable__copy">
        {composerDisabledReason}
      </span>
      {composerDisabledAction || otherAvailableTargets.length > 0 ? (
        <div className="session-chat-composer-unavailable__action">
          {otherAvailableTargets.map((target) => (
            <Button
              key={target.device_id}
              type="button"
              variant="primary"
              size="sm"
              data-testid={`session-continue-on-${target.device_id}`}
              onClick={() => onSelectTarget(target)}
            >
              Continue on {target.machine_name}
            </Button>
          ))}
          {composerDisabledAction}
        </div>
      ) : null}
    </div>
  );
}

export function ContinuationTargetBanner({
  selectedContinuationTarget,
  selectedTargetCwd,
  isSessionExecuting,
  activeMachineName,
  relocatedTargetUnavailableReason,
  modelResetToMachine,
  hasAttachments,
  onOpenPopover,
  onReset,
  onClearAttachments,
}: {
  selectedContinuationTarget: SessionContinuationTarget | null;
  selectedTargetCwd: string;
  isSessionExecuting: boolean;
  activeMachineName: string | null;
  relocatedTargetUnavailableReason: string | null;
  modelResetToMachine?: string | null;
  hasAttachments: boolean;
  onOpenPopover: () => void;
  onReset: () => void;
  onClearAttachments: () => void;
}) {
  return (
    <>
      <div
        className="session-continuation-banner"
        data-testid="session-continuation-banner"
      >
        <span
          className="session-continuation-banner__copy"
          role="status"
          aria-live="polite"
        >
          {selectedContinuationTarget ? (
            <>
              Continues on <strong>{selectedContinuationTarget.machine_name}</strong>
              {" · "}
              <code>{selectedTargetCwd || selectedContinuationTarget.default_cwd}</code>
              {" · "}
              {selectedContinuationTarget.mechanism === "native_fork"
                ? "full history"
                : "handoff brief"}
              {modelResetToMachine ? ` · using ${modelResetToMachine}'s default model` : ""}
              {isSessionExecuting ? " · origin running (forks current state)" : ""}
            </>
          ) : (
            <>
              <strong>{activeMachineName}</strong> unavailable ({relocatedTargetUnavailableReason}). Pick another machine or Reset.
            </>
          )}
        </span>
        <div className="session-continuation-banner__actions">
          <button
            type="button"
            className="session-continuation-banner__link"
            onClick={onOpenPopover}
          >
            {selectedContinuationTarget ? "Folder" : "Switch"}
          </button>
          <button
            type="button"
            className="session-continuation-banner__link"
            data-testid="session-continuation-reset"
            onClick={onReset}
          >
            Reset
          </button>
        </div>
      </div>
      {hasAttachments ? (
        <div
          className="session-continuation-attachments-note"
          data-testid="session-continuation-attachments-note"
          role="status"
        >
          <span>Images don&apos;t carry over when switching machines.</span>
          <button
            type="button"
            className="session-continuation-banner__link"
            onClick={onClearAttachments}
          >
            Clear images
          </button>
        </div>
      ) : null}
    </>
  );
}

export function HeadlessApprovalConfirm({
  activeMachineName,
  rememberSkipApproval,
  onRememberChange,
  onConfirm,
  onCancel,
  onOpenResume,
}: {
  activeMachineName: string | null;
  rememberSkipApproval: boolean;
  onRememberChange: (checked: boolean) => void;
  onConfirm: () => void;
  onCancel: () => void;
  onOpenResume?: () => void;
}) {
  return (
    <div
      className="session-approval-confirm"
      role="alertdialog"
      aria-label="Confirm headless auto-approve"
      data-testid="session-approval-confirm"
    >
      <div className="session-approval-confirm__title">
        Run on {activeMachineName || "this machine"} without approval prompts?
      </div>
      <p className="session-approval-confirm__copy">
        Exit the agent in the original terminal first. In Console, the agent can edit files and run commands without asking you.
      </p>
      <div className="session-approval-confirm__actions">
        <Button
          type="button"
          variant="primary"
          size="sm"
          onClick={onConfirm}
          data-testid="session-approval-confirm-send"
        >
          Send on {activeMachineName || "machine"}
        </Button>
        {onOpenResume ? (
          <Button
            type="button"
            variant="secondary"
            size="sm"
            onClick={onOpenResume}
            data-testid="session-approval-confirm-terminal"
          >
            Use terminal instead
          </Button>
        ) : null}
        <Button
          type="button"
          variant="ghost"
          size="sm"
          onClick={onCancel}
          data-testid="session-approval-confirm-cancel"
        >
          Cancel
        </Button>
        <label className="session-approval-confirm__remember">
          <input
            type="checkbox"
            checked={rememberSkipApproval}
            onChange={(event) => onRememberChange(event.target.checked)}
            data-testid="session-approval-confirm-remember"
          />
          Don&apos;t ask again
        </label>
      </div>
    </div>
  );
}
