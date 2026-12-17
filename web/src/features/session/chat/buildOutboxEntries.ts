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
import type { InputRow } from "@/shared/session/model/inputRows";
import { failedBeforeRecorded, isSettledDelivery } from "./unrecordedInputs";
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
  isSubmitting: boolean;
  /** Request ids the loaded transcript rows carry: those sends show as their rows. */
  echoed: ReadonlySet<string>;
  /** The server's input rows, in its order (`inputs=rows`). */
  inputRows: readonly InputRow[];
  /** This page's own sends' receipts, read by request id while the rows lack them. */
  exactReceipts?: ReadonlyMap<string, QueuedInputSummary>;
  pendingManagedLocalInputs: PendingManagedLocalInput[];
  turnEndedDraft: TurnEndedDraft | null;
  outboxActionsRef: RefObject<OutboxActionHandlers>;
  onDismissTurnEndedDraft: () => void;
  /** The machine this session runs on, for "Waiting for cinder". */
  machineName?: string | null;
}

// A saved send whose machine is not connected: it waits for that machine and
// starts when it connects, so it reads as waiting, not stale or failed.
function waitingForMachine(row: QueuedInputSummary | null | undefined): boolean {
  return row?.waiting_for_machine === true;
}

// A Console turn has the send and is starting its provider, which does not
// hold the message yet.
function startingProvider(
  intent: string | null | undefined,
  turnState: string | null | undefined,
  row: QueuedInputSummary | null | undefined,
): boolean {
  return (
    intent !== "steer" &&
    (turnState === "starting" || turnState === "active") &&
    (row == null || row.status === "delivering") &&
    !waitingForMachine(row)
  );
}

export function buildOutboxEntries({
  sessionId,
  ownsManagedInputs,
  isManagedLocal,
  isComposerDisabled,
  isSubmitting,
  echoed,
  inputRows,
  exactReceipts,
  pendingManagedLocalInputs,
  turnEndedDraft,
  outboxActionsRef,
  onDismissTurnEndedDraft,
  machineName = null,
}: BuildOutboxEntriesOptions): OutboxEntry[] {
  if (!ownsManagedInputs) return [];
  const canEditInComposer = isManagedLocal && !isComposerDisabled;
  const copyAction = (text: string) => ({
    label: "Copy",
    onClick: () => void copyToClipboard(text),
  });
  const rowFor = (clientRequestId: string) =>
    inputRows.find((row) => row.input.client_request_id === clientRequestId);
  // The exact read is this page's own copy, kept only while the server's
  // rows lack the send; the row wins once it is here.
  const receiptFor = (clientRequestId: string) =>
    rowFor(clientRequestId)?.input ?? exactReceipts?.get(clientRequestId);
  // Where the server put it. A send the server has no row for waits at the tail.
  const placedAs = (row: InputRow | undefined): Pick<OutboxEntry, "placement" | "after"> =>
    row ? { placement: row.placement, after: row.after } : {};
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
    row: QueuedInputSummary | null | undefined,
  ): OutboxEntryState =>
    waitingForMachine(row)
      ? "offline"
      : receiptOutboxState(intent, row?.status ?? "delivering", false) ??
        (row?.status === "failed" ? "failed" : "unconfirmed");
  const offlineLabel = machineName ? `Waiting for ${machineName}` : null;
  const labelFor = (state: OutboxEntryState) => (state === "offline" ? offlineLabel : null);
  const failed: OutboxEntry[] = [];
  const inFlight: OutboxEntry[] = [];
  const queued: OutboxEntry[] = [];
  const placed: OutboxEntry[] = [];
  // Anchored entries stand among the rows where the server put them; the
  // rest wait at the tail in the order failed, in flight, queued.
  const push = (entry: OutboxEntry, tailList: OutboxEntry[]) => {
    if (entry.placement === "anchored") placed.push(entry);
    else tailList.push(entry);
  };

  const dismissedReceipts = readDismissedInputIds(sessionId);
  for (const inputRow of inputRows) {
    const row = inputRow.input;
    const clientRequestId = row.client_request_id;
    // The server leaves out an input its transcript row shows; a row this
    // page loaded since carries its request id. This page's own sends draw
    // from their pending entry, and a hidden one stays hidden.
    if (
      (clientRequestId && echoed.has(clientRequestId)) ||
      inTranscript(row) ||
      isEndedTurnSteer(row) ||
      (clientRequestId &&
        (pendingIds.has(clientRequestId) || dismissedReceipts.has(clientRequestId)))
    ) {
      continue;
    }
    const where = placedAs(inputRow);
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
      // A wake or a Longhouse notice started its turn; the server stands it
      // where that turn began.
      push(
        {
          key,
          clientRequestId,
          sentAt: row.created_at ?? null,
          text: row.text,
          attachments,
          state: "delivered",
          origin,
          ...where,
        },
        inFlight,
      );
      continue;
    }
    if (gaveUpWithoutAnswer(row)) {
      // Another client's send (this browser's own are pending rows).
      push({
        ...where,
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
      }, inFlight);
    } else if (
      hasUnknownDeliveryError(row.last_error) ||
      (turnState &&
        NONTERMINAL_CONSOLE_TURN_STATES.has(turnState) &&
        row.turn?.is_fresh !== true)
    ) {
      // Not settled yet: it waits, with nothing to press.
      const offline = waitingForMachine(row);
      const stale = !offline && !hasUnknownDeliveryError(row.last_error);
      const state: OutboxEntryState = offline
        ? "offline"
        : row.status === "delivered"
          ? "delivered"
          : "saved";
      push({
        ...where,
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state,
        label: labelFor(state),
        detail: stale ? STALE_CONSOLE_TURN_DETAIL : null,
      }, inFlight);
    } else if (turnState === "queued") {
      push({
        ...where,
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: waitingState(row.intent),
        actions: [cancelAction(row)],
      }, queued);
    } else if (
      turnState &&
      NONTERMINAL_CONSOLE_TURN_STATES.has(turnState)
    ) {
      const state = consoleTurnState(row.intent, row);
      push({
        ...where,
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state,
        label: labelFor(state),
        starting: startingProvider(row.intent, turnState, row),
        commandReply: row.command ?? null,
      }, inFlight);
    } else if (row.status === "delivering") {
      const state: OutboxEntryState = waitingForMachine(row)
        ? "offline"
        : receiptOutboxState(row.intent, row.status, false) ?? "saved";
      push({
        ...where,
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state,
        label: labelFor(state),
      }, inFlight);
    } else if (row.status === "queued") {
      push({
        ...where,
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: waitingState(row.intent),
        actions: [cancelAction(row)],
      }, queued);
    } else if (isSettledDelivery(row)) {
      // Delivered, and the transcript does not show it (yet): a steer the
      // provider has not written down, a send from another client, or one
      // its run lost. The receipt is its only record, so it stands where the
      // server put it, for every client.
      const lost = failedBeforeRecorded(row);
      push({
        ...where,
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: lost ? "failed" : "delivered",
        commandReply: row.command ?? null,
        detail: lost ? "the run ended before the agent read it" : null,
        actions: lost && clientRequestId ? [discardAction(clientRequestId)] : undefined,
      }, inFlight);
    } else if (
      row.status === "failed" ||
      (row.status === "cancelled" && row.last_error)
    ) {
      // The server says whether the failure happened before the provider read
      // the message (`last_error_retryable`). A delivery-unknown receipt may
      // have landed, and a turn that failed after it started may have taken
      // the prompt already, so those are never retryable.
      const retrySafe =
        row.status === "failed" &&
        !isComposerDisabled &&
        row.last_error_retryable === true;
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
      push({
        ...where,
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: "failed",
        detail: receiptFailureText(row) || "Input was cancelled before completion.",
        actions:
          failedReceiptActions.length > 0 ? failedReceiptActions : undefined,
      }, failed);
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
    const sendBase = {
      key,
      clientRequestId: pending.clientRequestId,
      sentAt: pending.sentAt,
      text: pending.text,
      attachments: summaries.map((summary, index) => ({
        ...summary,
        previewUrl: previews[index],
      })),
      warning: pending.legacyModelMissing ? LEGACY_MODEL_WARNING : null,
      commandReply: pending.commandReply ?? receipt?.command ?? null,
    };
    // The intent the server applied (`steer` when an `auto` entered a
    // running turn) once its receipt is here, else the one this page sent.
    const appliedIntent = receipt?.intent ?? pending.intent;
    // This page's own send, drawn from its pending entry, stands where the
    // server put its row; until the server has one it waits at the tail.
    const base = { ...placedAs(rowFor(pending.clientRequestId)), ...sendBase };
    if (pending.phase === "delivered") {
      const state =
        receiptOutboxState(appliedIntent, "delivered", !inTranscript(receipt)) ??
        "delivered";
      push({ ...base, state }, inFlight);
    } else if (
      pending.phase === "unknown" &&
      pending.deliveryStatus === "delivered" &&
      pending.detail === STALE_CONSOLE_TURN_DETAIL
    ) {
      push({ ...base, state: "delivered", detail: pending.detail }, inFlight);
    } else if (pending.phase === "unknown" && gaveUpWithoutAnswer(receipt)) {
      // The server waited for the machine past every budget and the
      // transcript never showed the message. It may still arrive (a late
      // echo settles it as delivered), so nothing here claims it failed,
      // and Retry is absent: the server will not re-send an input whose
      // first delivery may have happened.
      push({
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
      }, inFlight);
    } else if (pending.phase === "unknown") {
      // The row waits, with nothing to press, until the receipt says
      // delivered or failed. Its tick needs Longhouse's own receipt: a send
      // whose answers were lost keeps the clock, since it may not have landed.
      const state: OutboxEntryState = !receipt
        ? "sending"
        : waitingForMachine(receipt)
          ? "offline"
          : "saved";
      push({
        ...base,
        state,
        label: labelFor(state),
        detail:
          state === "saved" && pending.detail === STALE_CONSOLE_TURN_DETAIL
            ? STALE_CONSOLE_TURN_DETAIL
            : null,
      }, inFlight);
    } else if (pending.phase === "failed") {
      if (turnEndedDraft?.clientRequestId === pending.clientRequestId) {
        continue;
      }
      push({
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
                pending.retryable === true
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
      }, failed);
    } else if (pending.phase === "queued") {
      push({
        ...base,
        state: waitingState(appliedIntent),
        actions: receipt ? [cancelAction(receipt)] : undefined,
      }, queued);
    } else if (ACCEPTED_INPUT_PHASES.has(pending.phase)) {
      const state = consoleTurnState(appliedIntent, receipt);
      push({
        ...base,
        state,
        label: labelFor(state),
        starting: startingProvider(appliedIntent, receipt?.turn?.state ?? pending.phase, receipt),
      }, inFlight);
    } else {
      push({
        ...base,
        state: "sending",
        detail:
          pending.detail === HOST_LINK_COPY.sendQueued
            ? null
            : pending.detail ?? null,
      }, inFlight);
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
  // Anchored entries keep the server's order; the timeline stands each one
  // after the row it names.
  return [...placed, ...failed, ...inFlight, ...queued];
}
