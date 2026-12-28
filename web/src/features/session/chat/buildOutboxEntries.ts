import type { RefObject } from "react";
import type { QueuedInputSummary, ReceiptDelivery } from "@/shared/api/index";
import { copyToClipboard } from "@/shared/lib/clipboard";
import {
  isFollowUpIntent,
  receiptOutboxState,
  STEER_AFTER_REPLY_LABEL,
  type OutboxEntry,
  type OutboxEntryState,
} from "../OutboxRow";
import { sendPreviewUrls } from "./sendPreviews";
import type { InputRow } from "@/shared/session/model/inputRows";
import type { SessionStateFacts } from "@/shared/api/agents";
import {
  ACCEPTED_INPUT_PHASES,
  inTranscript,
  isEndedTurnSteer,
  NO_ANSWER_DETAIL,
  NOT_SENT_STATUS,
  readDismissedInputIds,
  receiptDelivery,
  receiptFailureText,
  STALE_CONSOLE_TURN_DETAIL,
  summarizeInputAttachments,
  type ManagedSendResult,
  type PendingManagedLocalInput,
} from "./inputOutboxStorage";

export interface OutboxActionHandlers {
  retry: (pending: PendingManagedLocalInput, autoRetryAttempt?: number) => Promise<ManagedSendResult>;
  cancel: (input: QueuedInputSummary) => Promise<void>;
  edit: (pending: PendingManagedLocalInput) => void;
  discard: (clientRequestId: string) => void;
  retryReceipt: (row: QueuedInputSummary) => Promise<void>;
  retryFailedPending: (pending: PendingManagedLocalInput) => Promise<void>;
  deliverNow: () => Promise<void>;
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
  outboxActionsRef: RefObject<OutboxActionHandlers>;
  /** The machine this session runs on, for "Waiting for cinder". */
  machineName?: string | null;
  /** What the engine says is open in the running turn. */
  liveWork?: SessionStateFacts["activity"]["live_work"];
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
  outboxActionsRef,
  machineName = null,
  liveWork = null,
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
  // How a send reads for each phase the server reports. The phase is the
  // server's (`delivery`); only the wording depends on the intent.
  const stateFor = (
    delivery: ReceiptDelivery,
    intent: string | null | undefined,
    status?: string | null,
  ): OutboxEntryState => {
    switch (delivery) {
      case "waiting_for_machine":
        return "offline";
      case "queued":
        return waitingState(intent);
      case "delivered":
        return "delivered";
      case "waiting_for_agent":
        return "steering";
      case "unread":
        return "unread";
      case "sending":
      case "starting":
        return intent === "steer" ? "steering" : "saved";
      case "stale":
        // Its machine has gone quiet. A message the provider already holds
        // still reads Delivered; the caveat rides in the detail.
        return status === "delivered" ? "delivered" : "saved";
      case "failed":
        return "failed";
      case "unconfirmed":
      case "cancelled":
        return "unconfirmed";
    }
  };
  const offlineLabel = machineName ? `Waiting for ${machineName}` : null;
  const labelFor = (state: OutboxEntryState) => {
    if (state === "offline") return offlineLabel;
    return state === "steering" && liveWork?.steer_point === "reply_end" ? STEER_AFTER_REPLY_LABEL : null;
  };
  // Only for a message the provider holds: one still on its way would miss it.
  const steerActions = (state: OutboxEntryState, delivery: ReceiptDelivery) =>
    state === "steering" && delivery === "waiting_for_agent" && liveWork?.can_deliver_now
      ? { actions: [{ label: "Stop and send now", onClick: () => void outboxActionsRef.current.deliverNow() }] }
      : {};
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
    const delivery = receiptDelivery(row);
    const entry = {
      ...where,
      key,
      clientRequestId,
      sentAt: row.created_at ?? null,
      text: row.text,
      attachments,
    };
    if (delivery === "unconfirmed") {
      // Another client's send (this browser's own are pending rows).
      push({
        ...entry,
        state: "unconfirmed",
        detail: NO_ANSWER_DETAIL,
        actions: [
          ...(row.text.trim().length > 0 ? [copyAction(row.text)] : []),
          ...(clientRequestId ? [hideAction(clientRequestId)] : []),
        ],
      }, inFlight);
    } else if (delivery === "queued") {
      push({
        ...entry,
        state: stateFor(delivery, row.intent),
        actions: [cancelAction(row)],
      }, queued);
    } else if (delivery === "failed" && row.status !== "delivered") {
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
        ...entry,
        state: "failed",
        detail: receiptFailureText(row) || "Input was cancelled before completion.",
        actions:
          failedReceiptActions.length > 0 ? failedReceiptActions : undefined,
      }, failed);
    } else if (delivery === "failed") {
      // Delivered, then its run failed before the transcript recorded it: the
      // agent never read it. The receipt is its only record.
      push({
        ...entry,
        state: "failed",
        commandReply: row.command ?? null,
        detail: "the run ended before the agent read it",
        actions: clientRequestId ? [discardAction(clientRequestId)] : undefined,
      }, inFlight);
    } else if (delivery !== "cancelled") {
      // Not settled, or delivered and the transcript does not show it (yet):
      // a steer the provider has not written down, a send from another
      // client, or one its run lost. The receipt is its only record, so it
      // stands where the server put it, for every client.
      const state = stateFor(delivery, row.intent, row.status);
      push({
        ...entry,
        state,
        label: labelFor(state),
        detail: delivery === "stale" ? STALE_CONSOLE_TURN_DETAIL : null,
        starting: delivery === "starting",
        commandReply: row.command ?? null,
        ...steerActions(state, delivery),
      }, inFlight);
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
      commandReply: pending.commandReply ?? receipt?.command ?? null,
    };
    // The intent the server applied (`steer` when an `auto` entered a
    // running turn) once its receipt is here, else the one this page sent.
    const appliedIntent = receipt?.intent ?? pending.intent;
    // This page's own send, drawn from its pending entry, stands where the
    // server put its row; until the server has one it waits at the tail, below
    // the running turn's work when it was sent into one.
    const placed: Pick<OutboxEntry, "placement" | "after"> = pending.midTurn ? { placement: "tail" } : {};
    const base = { ...placed, ...placedAs(rowFor(pending.clientRequestId)), ...sendBase };
    if (pending.phase === "delivered") {
      // Until the server has a receipt, a steer it took is one the agent has not read.
      const state = receipt
        ? stateFor(receiptDelivery(receipt), appliedIntent, "delivered")
        : receiptOutboxState(appliedIntent, "delivered", true) ?? "delivered";
      push({
        ...base,
        state,
        label: labelFor(state),
        ...(receipt ? steerActions(state, receiptDelivery(receipt)) : {}),
      }, inFlight);
    } else if (pending.phase === "unknown" && receiptDelivery(receipt) === "unconfirmed") {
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
      const delivery = receipt ? receiptDelivery(receipt) : null;
      const state: OutboxEntryState =
        delivery === null
          ? "sending"
          : delivery === "waiting_for_machine"
            ? "offline"
            : delivery === "stale" && receipt?.status === "delivered"
              ? "delivered"
              : "saved";
      push({
        ...base,
        state,
        label: labelFor(state),
        detail: delivery === "stale" ? STALE_CONSOLE_TURN_DETAIL : null,
      }, inFlight);
    } else if (pending.phase === "failed") {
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
                  onClick: () => void outboxActionsRef.current.retry(pending),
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
      // The server has it and a Console turn runs on it. Before its receipt
      // is here the turn's own phase says it is starting its provider.
      const delivery: ReceiptDelivery = receipt
        ? receiptDelivery(receipt)
        : pending.phase === "starting" || pending.phase === "active"
          ? "starting"
          : "sending";
      const state = stateFor(delivery, appliedIntent);
      push({
        ...base,
        state,
        label: labelFor(state),
        starting: delivery === "starting" && appliedIntent !== "steer",
      }, inFlight);
    } else {
      push({
        ...base,
        state: "sending",
        detail: pending.detail ?? null,
      }, inFlight);
    }
  }

  // Anchored entries keep the server's order; the timeline stands each one
  // after the row it names.
  return [...placed, ...failed, ...inFlight, ...queued];
}
