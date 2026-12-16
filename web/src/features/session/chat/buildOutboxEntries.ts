import type { RefObject } from "react";
import type { QueuedInputSummary, SessionInputIntent } from "@/shared/api/index";
import { HOST_LINK_COPY } from "@/shared/hostLink/copy";
import { copyToClipboard } from "@/shared/lib/clipboard";
import { parseUTC } from "@/shared/lib/dateUtils";
import {
  isFollowUpIntent,
  receiptOutboxState,
  type OutboxEntry,
  type OutboxEntryState,
} from "../OutboxRow";
import { localSendCommandReply } from "./sendCommandReplies";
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
  /** The machine this session runs on, for "Waiting for cinder". */
  machineName?: string | null;
}

/**
 * When a send belongs among the transcript rows: its send time, or when a
 * queued Console turn actually began if that is later. A Console input queued
 * behind an earlier turn was handed to the provider at its turn's start, not
 * when the user typed it, so its row belongs after the earlier turn's output.
 * The turn's start on the executing machine's clock is authoritative when
 * present: transcript rows use that clock, and comparing them with the
 * server's receipt clock puts a send under its own reply on clock skew.
 */
type Placement = { at: string; transcriptAnchor: boolean };

function placementTime(
  createdAt: string | null | undefined,
  turnStartedAt: string | null | undefined,
  transcriptStartedAt: string | null | undefined,
): Placement | null {
  if (transcriptStartedAt) return { at: transcriptStartedAt, transcriptAnchor: true };
  if (!createdAt) return turnStartedAt ? { at: turnStartedAt, transcriptAnchor: false } : null;
  if (!turnStartedAt) return { at: createdAt, transcriptAnchor: false };
  const createdMs = parseUTC(createdAt).getTime();
  const turnMs = parseUTC(turnStartedAt).getTime();
  if (!Number.isFinite(createdMs)) return { at: turnStartedAt, transcriptAnchor: false };
  if (!Number.isFinite(turnMs)) return { at: createdAt, transcriptAnchor: false };
  return {
    at: turnMs > createdMs ? turnStartedAt : createdAt,
    transcriptAnchor: false,
  };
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
  isSessionExecuting,
  isSubmitting,
  loaded,
  receiptRows,
  pendingManagedLocalInputs,
  turnEndedDraft,
  outboxActionsRef,
  onDismissTurnEndedDraft,
  machineName = null,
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
      // A wake is what started its turn, so it stands where that turn began.
      // A scheduled wake-up has no transcript row to hand off to; left at the
      // tail it sat under the turn's own reply after the turn ended.
      const entry: OutboxEntry = {
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: "delivered",
        origin,
      };
      const placement = placementTime(
        row.created_at,
        row.turn?.started_at,
        row.turn?.transcript_started_at,
      );
      if (placement) placed.push({ ...entry, at: placement.at, transcriptAnchor: placement.transcriptAnchor });
      else inFlight.push(entry);
      continue;
    }
    if (inTranscript(row)) {
      // Linked to an event this page has not read yet. The event is newer
      // than every loaded row (or the page would show it), so the send
      // waits where that event will land; its event time keeps it above any
      // later row this page already has.
      const at = row.event_at ?? null;
      const entry: OutboxEntry = {
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state: "delivered",
      };
      if (at) placed.push({ ...entry, at, transcriptAnchor: true });
      else inFlight.push(entry);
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
      const offline = waitingForMachine(row);
      const stale = !offline && !hasUnknownDeliveryError(row.last_error);
      const state: OutboxEntryState = offline
        ? "offline"
        : row.status === "delivered"
          ? "delivered"
          : "saved";
      // A lapsed heartbeat does not move a message the provider took back
      // under the replies of its own turn.
      const at =
        stale && state === "delivered" && row.intent !== "steer"
          ? placementTime(
              row.created_at,
              row.turn?.started_at,
              row.turn?.transcript_started_at,
            )
          : null;
      const entry: OutboxEntry = {
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state,
        label: labelFor(state),
        detail: stale ? STALE_CONSOLE_TURN_DETAIL : null,
      };
      if (at) placed.push({ ...entry, at: at.at, transcriptAnchor: at.transcriptAnchor });
      else inFlight.push(entry);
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
      const state = consoleTurnState(row.intent, row);
      // The provider has this send in a running turn. Its reply rows may be
      // saved before its own row exists (a Codex `/goal` has no user row), so
      // place it by when the turn began instead of pinning it under the reply.
      const at =
        row.intent !== "steer" &&
        state !== "offline" &&
        state !== "failed" &&
        state !== "waiting" &&
        state !== "follow-up"
          ? placementTime(
              row.created_at,
              row.turn?.started_at,
              row.turn?.transcript_started_at,
            )
          : null;
      const entry: OutboxEntry = {
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state,
        label: labelFor(state),
        starting: startingProvider(row.intent, turnState, row),
      };
      if (at) placed.push({ ...entry, at: at.at, transcriptAnchor: at.transcriptAnchor });
      else inFlight.push(entry);
    } else if (row.status === "delivering") {
      const state: OutboxEntryState = waitingForMachine(row)
        ? "offline"
        : receiptOutboxState(row.intent, row.status, false) ?? "saved";
      inFlight.push({
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        state,
        label: labelFor(state),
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
      const placement = placementTime(
        row.created_at,
        row.turn?.started_at,
        row.turn?.transcript_started_at,
      );
      placed.push({
        key,
        clientRequestId,
        sentAt: row.created_at ?? null,
        text: row.text,
        attachments,
        at: placement?.at ?? row.created_at,
        transcriptAnchor: placement?.transcriptAnchor ?? false,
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
      commandReply: pending.commandReply ?? localSendCommandReply(pending.clientRequestId),
    };
    // The intent the server applied (`steer` when an `auto` entered a
    // running turn) once its receipt is here, else the one this page sent.
    const appliedIntent = receipt?.intent ?? pending.intent;
    const placementAt =
      appliedIntent !== "steer" && receipt?.created_at
        ? placementTime(
            receipt.created_at,
            receipt.turn?.started_at,
            receipt.turn?.transcript_started_at,
          )
        : null;
    if (pending.phase === "delivered") {
      const state =
        receiptOutboxState(appliedIntent, "delivered", !inTranscript(receipt)) ??
        "delivered";
      const entry: OutboxEntry = { ...base, state };
      if (placementAt && state !== "steering") {
        placed.push({
          ...entry,
          at: placementAt.at,
          transcriptAnchor: placementAt.transcriptAnchor,
        });
      } else inFlight.push(entry);
    } else if (
      pending.phase === "unknown" &&
      pending.deliveryStatus === "delivered" &&
      pending.detail === STALE_CONSOLE_TURN_DETAIL
    ) {
      const entry: OutboxEntry = { ...base, state: "delivered", detail: pending.detail };
      if (placementAt) {
        placed.push({
          ...entry,
          at: placementAt.at,
          transcriptAnchor: placementAt.transcriptAnchor,
        });
      } else inFlight.push(entry);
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
      // The row waits, with nothing to press, until the receipt says
      // delivered or failed. Its tick needs Longhouse's own receipt: a send
      // whose answers were lost keeps the clock, since it may not have landed.
      const state: OutboxEntryState = !receipt
        ? "sending"
        : waitingForMachine(receipt)
          ? "offline"
          : "saved";
      inFlight.push({
        ...base,
        state,
        label: labelFor(state),
        detail:
          state === "saved" && pending.detail === STALE_CONSOLE_TURN_DETAIL
            ? STALE_CONSOLE_TURN_DETAIL
            : null,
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
      });
    } else if (pending.phase === "queued") {
      queued.push({
        ...base,
        state: waitingState(appliedIntent),
        actions: receipt ? [cancelAction(receipt)] : undefined,
      });
    } else if (ACCEPTED_INPUT_PHASES.has(pending.phase)) {
      const state = consoleTurnState(appliedIntent, receipt);
      const entry: OutboxEntry = {
        ...base,
        state,
        label: labelFor(state),
        starting: startingProvider(appliedIntent, receipt?.turn?.state ?? pending.phase, receipt),
      };
      if (
        placementAt &&
        state !== "offline" &&
        state !== "steering" &&
        state !== "failed" &&
        state !== "waiting" &&
        state !== "follow-up"
      ) {
        placed.push({
          ...entry,
          at: placementAt.at,
          transcriptAnchor: placementAt.transcriptAnchor,
        });
      } else {
        inFlight.push(entry);
      }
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
