import type { RefObject } from "react";
import type { QueuedInputSummary, SessionInputIntent } from "@/shared/api/index";
import { HOST_LINK_COPY } from "@/shared/hostLink/copy";
import { copyToClipboard } from "@/shared/lib/clipboard";
import {
  isFollowUpIntent,
  receiptOutboxState,
  type OutboxEntry,
  type OutboxEntryState,
} from "../OutboxRow";
import { sendPreviewUrls } from "./sendPreviews";
import {
  failedBeforeRecorded,
  isSettledDelivery,
  sentBeforeNewestRow,
  steerAwaitingRow,
  transcriptShowsSend,
  type LoadedTranscript,
} from "./unrecordedInputs";
import {
  ACCEPTED_INPUT_PHASES,
  gaveUpWithoutAnswer,
  hasUnknownDeliveryError,
  inTranscript,
  isEndedTurnSteer,
  LEGACY_MODEL_WARNING,
  NO_ANSWER_DETAIL,
  NONTERMINAL_CONSOLE_TURN_STATES,
  NOT_SENT_STATUS,
  readDismissedInputIds,
  receiptFailureText,
  STALE_CONSOLE_TURN_DETAIL,
  summarizeInputAttachments,
  type ManagedSendOptions,
  type ManagedSendResult,
  type PendingManagedLocalInput,
  type TurnEndedDraft,
} from "./inputOutboxStorage";

// Failures the provider reported before it could read the message. A Console
// turn that fails after it started also fails its receipt, and its prompt may
// already be in the transcript, so only these codes make a retry safe.
const PRE_DELIVERY_FAILURE_CODES: Record<string, true> = {
  provider_auth_required: true,
  provider_auth_missing: true,
  provider_auth_invalid: true,
  provider_auth_helper_failed: true,
  provider_launch_failed: true,
  provider_model_unavailable: true,
  provider_not_found: true,
  model_not_found: true,
  cwd_not_found: true,
  send_failed: true,
  pi_native_send_failed: true,
  omp_native_send_failed: true,
  steer_failed: true,
  steer_not_accepted: true,
};

export interface OutboxActionHandlers {
  retry: (
    message: string,
    intent?: SessionInputIntent,
    attachments?: { blob: Blob; filename: string }[],
    options?: ManagedSendOptions,
  ) => Promise<ManagedSendResult>;
  cancel: (input: QueuedInputSummary) => Promise<void>;
  followUpInstead: () => Promise<void>;
  edit: (pending: PendingManagedLocalInput) => void;
  discard: (clientRequestId: string) => void;
  retryReceipt: (row: QueuedInputSummary) => Promise<void>;
  retryFailedPending: (pending: PendingManagedLocalInput) => Promise<void>;
}

interface BuildOutboxEntriesOptions {
  sessionId: string;
  ownsManagedInputs: boolean;
  isManagedLocal: boolean;
  isComposerDisabled: boolean;
  isSessionExecuting: boolean;
  isSubmitting: boolean;
  loaded: LoadedTranscript;
  receiptRows: QueuedInputSummary[];
  pendingManagedLocalInputs: PendingManagedLocalInput[];
  turnEndedDraft: TurnEndedDraft | null;
  outboxActionsRef: RefObject<OutboxActionHandlers>;
  onDismissTurnEndedDraft: () => void;
}

export function buildOutboxEntries({
  sessionId,
  ownsManagedInputs,
  isManagedLocal,
  isComposerDisabled,
  isSessionExecuting,
  isSubmitting,
  loaded,
  receiptRows,
  pendingManagedLocalInputs,
  turnEndedDraft,
  outboxActionsRef,
  onDismissTurnEndedDraft,
}: BuildOutboxEntriesOptions): OutboxEntry[] {
  if (!ownsManagedInputs) return [];
  const rows = receiptRows;
  const canEditInComposer = isManagedLocal && !isComposerDisabled;
  const copyAction = (text: string) => ({
    label: "Copy",
    onClick: () => void copyToClipboard(text),
  });
  const receiptFor = (clientRequestId: string) =>
    rows.find((row) => row.client_request_id === clientRequestId);
  const pendingIds = new Set(
    pendingManagedLocalInputs.map((pending) => pending.clientRequestId),
  );
  const cancelAction = (row: QueuedInputSummary) => ({
    label: "Cancel",
    onClick: () => void outboxActionsRef.current.cancel(row),
  });
  // "Discard" only for a send that never reached the agent; one that may
  // have is hidden, never discarded (same local dismissal, honest verb).
  const discardAction = (clientRequestId: string) => ({
    label: "Discard",
    onClick: () => outboxActionsRef.current.discard(clientRequestId),
  });
  const hideAction = (clientRequestId: string) => ({
    label: "Hide",
    onClick: () => outboxActionsRef.current.discard(clientRequestId),
  });
  // Labels match iOS (WebTranscriptPayloadBuilder.submittedStatus): they
  // come from the receipt's status and the intent the server applied.
  const waitingState = (intent: string | null | undefined): OutboxEntryState =>
    isFollowUpIntent(intent) ? "follow-up" : "waiting";
  // A running Console turn's receipt says how far its input got.
  const consoleTurnState = (
    intent: string | null | undefined,
    status: string | null | undefined,
  ): OutboxEntryState =>
    receiptOutboxState(intent, status ?? "delivering", false) ??
    (status === "failed" ? "failed" : "unconfirmed");
  const failed: OutboxEntry[] = [];
  const inFlight: OutboxEntry[] = [];
  const queued: OutboxEntry[] = [];
  const placed: OutboxEntry[] = [];

  const dismissedReceipts = readDismissedInputIds(sessionId);
  for (const row of rows) {
    const clientRequestId = row.client_request_id;
    // The loaded rows show it: its own row would be a second copy. A linked
    // send whose event this page has not read yet keeps its row until the
    // read brings the event in, so the user's message never blanks.
    if (
      transcriptShowsSend(row, loaded) ||
      isEndedTurnSteer(row) ||
      (clientRequestId &&
        (pendingIds.has(clientRequestId) || dismissedReceipts.has(clientRequestId)))
    ) {
      continue;
    }
    const key = `receipt:${clientRequestId ?? row.live_input_id ?? row.id ?? "unknown"}`;
    const turnState = row.turn?.state;
    const previews = sendPreviewUrls(clientRequestId, (row.attachments ?? []).map((attachment) => attachment.url));
    const attachments = (row.attachments ?? []).map((attachment, index) => ({
      filename: attachment.filename,
      mimeType: attachment.mime_type,
      byteSize: attachment.byte_size,
      previewUrl: previews[index],
    }));
    const origin = row.origin === "wake" || row.origin === "longhouse" ? row.origin : "user";
    if (origin !== "user") {
      inFlight.push({
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: "delivered",
        origin,
      });
      continue;
    }
    if (inTranscript(row)) {
      // Linked to an event this page has not read yet. The event is newer
      // than every loaded row (or the page would show it), so the send
      // waits at the bottom, where its event will land, whatever its turn
      // says: never at its send time, above a reply saved after it.
      inFlight.push({
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: "delivered",
      });
      continue;
    }
    if (gaveUpWithoutAnswer(row)) {
      // Another client's send (this browser's own are pending rows).
      inFlight.push({
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: "unconfirmed",
        detail: NO_ANSWER_DETAIL,
        actions: [
          ...(row.text.trim().length > 0 ? [copyAction(row.text)] : []),
          ...(clientRequestId ? [hideAction(clientRequestId)] : []),
        ],
      });
    } else if (
      hasUnknownDeliveryError(row.last_error) ||
      (turnState &&
        NONTERMINAL_CONSOLE_TURN_STATES.has(turnState) &&
        row.turn?.is_fresh !== true)
    ) {
      // Not settled yet: it waits, with nothing to press.
      const stale = !hasUnknownDeliveryError(row.last_error);
      inFlight.push({
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: row.status === "delivered" ? "delivered" : "sending",
        detail: stale ? STALE_CONSOLE_TURN_DETAIL : null,
      });
    } else if (turnState === "queued") {
      queued.push({
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: waitingState(row.intent),
        actions: [cancelAction(row)],
      });
    } else if (
      turnState &&
      NONTERMINAL_CONSOLE_TURN_STATES.has(turnState)
    ) {
      inFlight.push({
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: consoleTurnState(row.intent, row.status),
      });
    } else if (row.status === "delivering") {
      inFlight.push({
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: receiptOutboxState(row.intent, row.status, false) ?? "sending",
      });
    } else if (row.status === "queued") {
      queued.push({
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: waitingState(row.intent),
        actions: [cancelAction(row)],
      });
    } else if (
      isSettledDelivery(row) &&
      row.created_at &&
      !failedBeforeRecorded(row) &&
      (!sentBeforeNewestRow(row, loaded) || steerAwaitingRow(row, loaded, isSessionExecuting))
    ) {
      // Delivered after every row this page has read, or a steer its running
      // turn has not written down yet: its event may be on the way, so it
      // waits at the bottom, below anything it came after.
      inFlight.push({
        key,
        clientRequestId,
        sentAt: row.created_at,
        text: row.text,
        attachments,
        state: "delivered",
      });
    } else if (isSettledDelivery(row) && row.created_at) {
      // Delivered, the transcript has moved past it and does not show it:
      // a steer the provider never wrote down, a send from another client,
      // or one its run lost. The receipt is the only record, so it stands
      // at the time it was sent, among the transcript rows, for every client.
      const lost = failedBeforeRecorded(row);
      placed.push({
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        at: row.created_at,
        state: lost
          ? "failed"
          : "delivered",
        detail: lost ? "the run ended before the agent read it" : null,
        actions:
          lost && clientRequestId
            ? [discardAction(clientRequestId)]
            : undefined,
      });
    } else if (
      row.status === "failed" ||
      (row.status === "cancelled" && row.last_error)
    ) {
      // A failed receipt the provider reported before it could read the
      // message. A delivery-unknown receipt may have landed, and a turn that
      // failed after it started may have taken the prompt already.
      const failureCode =
        row.last_error_code ??
        (row.last_error
          ? row.last_error.split(":", 1)[0].trim().toLowerCase()
          : null);
      const retrySafe =
        row.status === "failed" &&
        !isComposerDisabled &&
        failureCode !== null &&
        PRE_DELIVERY_FAILURE_CODES[failureCode] === true;
      const failedReceiptActions = [
        ...(retrySafe && clientRequestId
          ? [
              {
                label: "Retry",
                disabled: isSubmitting,
                onClick: () =>
                  void outboxActionsRef.current.retryReceipt(row),
              },
            ]
          : []),
        ...(!canEditInComposer && row.text.trim().length > 0
          ? [copyAction(row.text)]
          : []),
        ...(clientRequestId ? [discardAction(clientRequestId)] : []),
      ];
      failed.push({
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: "failed",
        detail: receiptFailureText(row) || "Input was cancelled before completion.",
        actions:
          failedReceiptActions.length > 0 ? failedReceiptActions : undefined,
      });
    }
  }

  for (const pending of pendingManagedLocalInputs) {
    const key = `pending:${pending.clientRequestId}`;
    const receipt = receiptFor(pending.clientRequestId);
    const summaries =
      pending.attachmentSummaries ??
      summarizeInputAttachments(pending.attachments);
    const receiptUrls = receipt?.attachments?.map((attachment) => attachment.url) ?? [];
    const previews = sendPreviewUrls(
      pending.clientRequestId,
      summaries.map((_, index) => receiptUrls[index]),
    );
    const base = {
      key,
      clientRequestId: pending.clientRequestId,
      sentAt: pending.sentAt,
      text: pending.text,
      attachments: summaries.map((summary, index) => ({
        ...summary,
        previewUrl: previews[index],
      })),
      warning: pending.legacyModelMissing ? LEGACY_MODEL_WARNING : null,
    };
    // The intent the server applied (`steer` when an `auto` entered a
    // running turn) once its receipt is here, else the one this page sent.
    const appliedIntent = receipt?.intent ?? pending.intent;
    if (pending.phase === "delivered") {
      inFlight.push({
        ...base,
        state:
          receiptOutboxState(appliedIntent, "delivered", !inTranscript(receipt)) ??
          "delivered",
      });
    } else if (
      pending.phase === "unknown" &&
      pending.deliveryStatus === "delivered" &&
      pending.detail === STALE_CONSOLE_TURN_DETAIL
    ) {
      inFlight.push({ ...base, state: "delivered", detail: pending.detail });
    } else if (pending.phase === "unknown" && gaveUpWithoutAnswer(receipt)) {
      // The server waited for the machine past every budget and the
      // transcript never showed the message. It may still arrive (a late
      // echo settles it as delivered), so nothing here claims it failed,
      // and Retry is absent: the server will not re-send an input whose
      // first delivery may have happened.
      inFlight.push({
        ...base,
        state: "unconfirmed",
        detail: NO_ANSWER_DETAIL,
        actions: [
          ...(canEditInComposer
            ? [{ label: "Edit", onClick: () => outboxActionsRef.current.edit(pending) }]
            : pending.text.trim().length > 0
              ? [copyAction(pending.text)]
              : []),
          hideAction(pending.clientRequestId),
        ],
      });
    } else if (pending.phase === "unknown") {
      // Longhouse has it or may have it: the row waits, with nothing to
      // press, until the receipt says delivered or failed.
      inFlight.push({
        ...base,
        state: "sending",
        detail: pending.detail === STALE_CONSOLE_TURN_DETAIL ? STALE_CONSOLE_TURN_DETAIL : null,
      });
    } else if (pending.phase === "failed") {
      if (turnEndedDraft?.clientRequestId === pending.clientRequestId) {
        continue;
      }
      failed.push({
        ...base,
        state: "failed",
        detail: pending.detail || "Input delivery failed.",
        actions: [
          ...(pending.deliveryStatus === NOT_SENT_STATUS && !pending.attachmentsLost
            ? [
                {
                  label: "Retry",
                  disabled: isSubmitting,
                  onClick: () =>
                    void outboxActionsRef.current.retry(
                      pending.text,
                      pending.intent,
                      pending.attachments,
                      {
                        existingClientRequestId: pending.clientRequestId,
                        model: pending.model,
                        ...(pending.effort !== undefined ? { effort: pending.effort } : {}),
                        legacyModelMissing: pending.legacyModelMissing,
                      },
                    ),
                },
              ]
            : pending.deliveryStatus === "failed" &&
                !pending.attachmentsLost &&
                !isComposerDisabled &&
                PRE_DELIVERY_FAILURE_CODES[pending.failureCode ?? ""] === true
              ? [
                  {
                    label: "Retry",
                    disabled: isSubmitting,
                    onClick: () =>
                      void outboxActionsRef.current.retryFailedPending(
                        pending,
                      ),
                  },
                ]
              : []),
          ...(canEditInComposer
            ? [
                {
                  label: "Edit",
                  onClick: () => outboxActionsRef.current.edit(pending),
                },
              ]
            : pending.text.trim().length > 0
              ? [copyAction(pending.text)]
              : []),
          discardAction(pending.clientRequestId),
        ],
      });
    } else if (pending.phase === "queued") {
      queued.push({
        ...base,
        state: waitingState(appliedIntent),
        actions: receipt ? [cancelAction(receipt)] : undefined,
      });
    } else if (ACCEPTED_INPUT_PHASES.has(pending.phase)) {
      inFlight.push({
        ...base,
        state: consoleTurnState(appliedIntent, receipt?.status),
      });
    } else {
      inFlight.push({
        ...base,
        state: "sending",
        detail:
          pending.detail === HOST_LINK_COPY.sendQueued
            ? null
            : pending.detail ?? null,
      });
    }
  }

  if (turnEndedDraft) {
    failed.push({
      key: `turn-ended:${turnEndedDraft.clientRequestId}`,
      text: turnEndedDraft.text,
      state: "failed",
      detail: "the turn ended before it arrived",
      actions: [
        {
          label: "Follow up instead",
          onClick: () => void outboxActionsRef.current.followUpInstead(),
        },
        { label: "Dismiss", onClick: onDismissTurnEndedDraft },
      ],
    });
  }
  return [...placed, ...failed, ...inFlight, ...queued];
}
