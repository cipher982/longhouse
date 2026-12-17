import type { Dispatch, RefObject, SetStateAction } from "react";
import type { QueryClient } from "@tanstack/react-query";
import {
  fetchSessionInput,
  postSessionInput,
  postSessionInputMultipart,
  type QueuedInputSummary,
  type SessionInputIntent,
  type SessionInputResponse,
  type SessionLockInfo,
} from "@/shared/api/index";
import { HOST_LINK_COPY } from "@/shared/hostLink/copy";
import { hostLinkStore } from "@/shared/hostLink/store";
import { rememberSendCommandReply } from "./sendCommandReplies";
import { rememberSendPreviews } from "./sendPreviews";
import type { OutboxActionHandlers } from "./buildOutboxEntries";
import {
  activeConsoleTurnPhase,
  autoRetryDelayMs,
  clearInputOutbox,
  dismissInputReceipt,
  hasUnknownDeliveryError,
  IDEMPOTENCY_CONFLICT_ERROR,
  inTranscript,
  isTransientSendFailure,
  newClientRequestId,
  NONTERMINAL_CONSOLE_TURN_STATES,
  persistInputOutbox,
  receiptFailureText,
  RECONNECTING_DETAIL,
  sendRequestSignal,
  setInputWaitingForHostUpdate,
  STALE_CONSOLE_TURN_DETAIL,
  stoppedAfterDelivery,
  structuredInputErrorDetail,
  UNCONFIRMED_DELIVERY_ERROR,
  type ManagedSendOptions,
  type ManagedSendResult,
  type PendingManagedLocalInput,
  type TurnEndedDraft,
} from "./inputOutboxStorage";

interface SendManagedLocalInputContext {
  sessionId: string;
  selectedModel: string;
  selectedModelExplicit: boolean;
  selectedEffort: string | null;
  selectedEffortExplicit: boolean;
  queryClient: QueryClient;
  postsInFlightRef: RefObject<Set<string>>;
  autoRetryTimersRef: RefObject<Map<string, ReturnType<typeof setTimeout>>>;
  hostResumeRetryWaitersRef: RefObject<Map<string, (() => void) | null>>;
  outboxActionsRef: RefObject<OutboxActionHandlers>;
  setPendingManagedLocalInputs: Dispatch<SetStateAction<PendingManagedLocalInput[]>>;
  setIsSubmitting: Dispatch<SetStateAction<boolean>>;
  setError: Dispatch<SetStateAction<string | null>>;
  setTurnEndedDraft: Dispatch<SetStateAction<TurnEndedDraft | null>>;
  markInputDelivered: (
    clientRequestId: string,
    serverInputId: number | null | undefined,
    serverLiveInputId?: string | null,
  ) => void;
  refreshAfterSend: () => void;
  queueSendUntilHostServes: (
    message: string,
    intent: SessionInputIntent,
    attachments: { blob: Blob; filename: string }[],
    options: ManagedSendOptions,
    clientRequestId: string,
    model: string | null | undefined,
    effort?: string | null,
  ) => ManagedSendResult;
}

export async function sendManagedLocalInput(
  ctx: SendManagedLocalInputContext,
  message: string,
  intent: SessionInputIntent = "auto",
  attachments: { blob: Blob; filename: string }[] = [],
  options: ManagedSendOptions = {},
): Promise<ManagedSendResult> {
  const {
    sessionId,
    selectedModel,
    selectedModelExplicit,
    selectedEffort,
    selectedEffortExplicit,
    queryClient,
    postsInFlightRef,
    autoRetryTimersRef,
    hostResumeRetryWaitersRef,
    outboxActionsRef,
    setPendingManagedLocalInputs,
    setIsSubmitting,
    setError,
    setTurnEndedDraft,
    markInputDelivered,
    refreshAfterSend,
    queueSendUntilHostServes,
  } = ctx;

  const clientRequestId =
    options.existingClientRequestId ?? newClientRequestId();
  const model =
    Object.prototype.hasOwnProperty.call(options, "model")
      ? options.model
      : selectedModel.trim() || null;
  const includeModel =
    Object.prototype.hasOwnProperty.call(options, "model") ||
    selectedModelExplicit;
  const effort =
    Object.prototype.hasOwnProperty.call(options, "effort")
      ? options.effort
      : selectedEffort?.trim().toLowerCase() || null;
  const includeEffort =
    Object.prototype.hasOwnProperty.call(options, "effort") ||
    selectedEffortExplicit;
  // A new send's row appears in the same frame the composer clears; the
  // storage write follows. If the write fails, the row goes and the
  // caller puts the draft back.
  const isNewSend = !options.existingClientRequestId;
  const sentAt = new Date().toISOString();
  // The row draws the images from these bytes in the frame it appears.
  rememberSendPreviews(
    clientRequestId,
    attachments.map((attachment) => attachment.blob),
  );
  const pendingFields = {
    text: message,
    clientRequestId,
    sentAt,
    serverInputId: null,
    serverLiveInputId: null,
    intent,
    model,
    ...(includeEffort ? { effort } : {}),
    legacyModelMissing: options.legacyModelMissing,
    attachments,
    phase: "submitting" as const,
    detail: options.autoRetryAttempt ? RECONNECTING_DETAIL : null,
  };
  // From here until its POST answers, the send's own answer is coming:
  // its receipt is not polled (the finally around the POST clears this).
  postsInFlightRef.current.add(clientRequestId);
  if (isNewSend) {
    setPendingManagedLocalInputs((current) => [...current, pendingFields]);
  }
  try {
    await persistInputOutbox(sessionId, {
      text: message,
      intent,
      clientRequestId,
      model,
      ...(includeEffort ? { effort } : {}),
      attachments,
    });
    if (hostResumeRetryWaitersRef.current.get(clientRequestId) === null) {
      setPendingManagedLocalInputs((current) =>
        current.map((pending) => {
          if (
            pending.clientRequestId === clientRequestId &&
            pending.detail === HOST_LINK_COPY.sendQueued
          ) {
            return { ...pending, detail: undefined };
          }
          return pending;
        }),
      );
      hostResumeRetryWaitersRef.current.delete(clientRequestId);
    }
  } catch (storageError) {
    const errorMessage =
      storageError instanceof Error
        ? storageError.message
        : "Could not persist input intent before sending";
    postsInFlightRef.current.delete(clientRequestId);
    if (isNewSend) {
      setPendingManagedLocalInputs((current) =>
        current.filter((pending) => pending.clientRequestId !== clientRequestId),
      );
    }
    if (hostResumeRetryWaitersRef.current.get(clientRequestId) === null) {
      hostResumeRetryWaitersRef.current.delete(clientRequestId);
      setInputWaitingForHostUpdate(sessionId, clientRequestId, false);
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? { ...pending, phase: "unknown", detail: errorMessage }
            : pending,
        ),
      );
    }
    setError(errorMessage);
    return { kind: "local-persistence-failed", error: errorMessage };
  }

  options.onPersisted?.();
  if (
    options.replacementClientRequestId &&
    options.replacementClientRequestId !== clientRequestId
  ) {
    try {
      dismissInputReceipt(
        sessionId,
        options.replacementClientRequestId,
      );
    } catch {
      setError("The replaced failure may remain visible on this device.");
    }
    clearInputOutbox(sessionId, options.replacementClientRequestId);
    setPendingManagedLocalInputs((current) =>
      current.filter(
        (pending) =>
          pending.clientRequestId !== options.replacementClientRequestId,
      ),
    );
  }
  const nextPending: PendingManagedLocalInput = pendingFields;
  setPendingManagedLocalInputs((current) => {
    const existing = current.some(
      (pending) => pending.clientRequestId === clientRequestId,
    );
    return existing
      ? current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? { ...nextPending, sentAt: pending.sentAt }
            : pending,
        )
      : [...current, nextPending];
  });
  setIsSubmitting(true);

  const setPendingReceipt = (receipt: QueuedInputSummary): ManagedSendResult => {
    const turnState = receipt.turn?.state;
    const terminalSuccess =
      turnState === "completed" ||
      (!turnState && receipt.status === "delivered") ||
      inTranscript(receipt);
    if (terminalSuccess) {
      markInputDelivered(
        clientRequestId,
        receipt.id,
        receipt.live_input_id,
      );
      return { kind: "accepted", clientRequestId };
    }
    const activePhase =
      receipt.turn?.is_fresh === true
        ? activeConsoleTurnPhase(turnState)
        : null;
    if (activePhase) {
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? {
                ...pending,
                phase: activePhase,
                serverInputId: receipt.id ?? pending.serverInputId,
                serverLiveInputId:
                  receipt.live_input_id ?? pending.serverLiveInputId,
              }
            : pending,
        ),
      );
      return { kind: "accepted", clientRequestId };
    }
    if (hasUnknownDeliveryError(receipt.last_error)) {
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? {
                ...pending,
                phase: "unknown",
                serverInputId: receipt.id ?? pending.serverInputId,
                serverLiveInputId:
                  receipt.live_input_id ?? pending.serverLiveInputId,
                deliveryStatus: receipt.status,
                detail: receiptFailureText(receipt),
              }
            : pending,
        ),
      );
      return {
        kind: "unknown",
        clientRequestId,
        error: UNCONFIRMED_DELIVERY_ERROR,
      };
    }
    if (stoppedAfterDelivery(receipt)) {
      markInputDelivered(clientRequestId, receipt.id, receipt.live_input_id);
      return { kind: "accepted", clientRequestId };
    }
    const terminalFailure =
      receipt.status === "failed" ||
      receipt.status === "cancelled" ||
      turnState === "failed" ||
      turnState === "cancelled";
    if (terminalFailure) {
      const detail =
        receiptFailureText(receipt) ||
        (receipt.status === "cancelled" || turnState === "cancelled"
          ? "Input was cancelled before completion."
          : "Input delivery failed.");
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? {
                ...pending,
                phase: "failed",
                serverInputId: receipt.id ?? pending.serverInputId,
                serverLiveInputId:
                  receipt.live_input_id ?? pending.serverLiveInputId,
                deliveryStatus: receipt.status ?? turnState,
                retryable: receipt.last_error_retryable === true,
                detail,
              }
            : pending,
        ),
      );
      setError(detail);
      return { kind: "accepted", clientRequestId };
    }
    if (
      turnState &&
      NONTERMINAL_CONSOLE_TURN_STATES.has(turnState) &&
      receipt.turn?.is_fresh !== true
    ) {
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? {
                ...pending,
                phase: "unknown",
                serverInputId: receipt.id ?? pending.serverInputId,
                serverLiveInputId:
                  receipt.live_input_id ?? pending.serverLiveInputId,
                deliveryStatus: receipt.status,
                detail: STALE_CONSOLE_TURN_DETAIL,
              }
            : pending,
        ),
      );
      return { kind: "accepted", clientRequestId };
    }
    // The request has answered, so this send is no longer "Sending…":
    // a receipt still delivering (or one the server could not settle)
    // is Not confirmed, with Retry, until its exact poll says more.
    const phase: PendingManagedLocalInput["phase"] =
      receipt.status === "queued" ? "queued" : "unknown";
    setPendingManagedLocalInputs((current) =>
      current.map((pending) =>
        pending.clientRequestId === clientRequestId
          ? {
              ...pending,
              phase,
              serverInputId: receipt.id ?? pending.serverInputId,
              serverLiveInputId:
                receipt.live_input_id ?? pending.serverLiveInputId,
              detail: receiptFailureText(receipt),
            }
          : pending,
      ),
    );
    return { kind: "accepted", clientRequestId };
  };

  const setRejected = (
    errorMessage: string,
    deliveryStatus?: string | null,
    serverInputId?: number | null,
    serverLiveInputId?: string | null,
  ): ManagedSendResult => {
    setPendingManagedLocalInputs((current) =>
      current.map((pending) =>
        pending.clientRequestId === clientRequestId
          ? {
              ...pending,
              phase: "failed",
              serverInputId: serverInputId ?? pending.serverInputId,
              serverLiveInputId:
                serverLiveInputId ?? pending.serverLiveInputId,
              deliveryStatus: deliveryStatus ?? null,
              detail: errorMessage,
            }
          : pending,
      ),
    );
    setError(errorMessage);
    return { kind: "rejected", clientRequestId, error: errorMessage };
  };

  try {
    if (
      hostLinkStore.getSnapshot().state === "updating" ||
      hostLinkStore.getSnapshot().state === "slow_update"
    ) {
      return queueSendUntilHostServes(
        message,
        intent,
        attachments,
        options,
        clientRequestId,
        model,
        includeEffort ? effort : undefined,
      );
    }
    const signal = sendRequestSignal();
    const result: SessionInputResponse = attachments.length
      ? await postSessionInputMultipart(
          sessionId,
          {
            text: message,
            attachments,
            intent,
            client_request_id: clientRequestId,
            ...(includeModel ? { model } : {}),
            ...(includeEffort ? { effort } : {}),
          },
          { signal },
        )
      : await postSessionInput(
          sessionId,
          {
            text: message,
            intent,
            client_request_id: clientRequestId,
            ...(includeModel ? { model } : {}),
            ...(includeEffort ? { effort } : {}),
          },
          { signal },
        );
    if (result.command) {
      rememberSendCommandReply(clientRequestId, result.command);
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? { ...pending, commandReply: result.command }
            : pending,
        ),
      );
    }
    const receipt = (result.queued ?? []).find(
      (row) => row.client_request_id === clientRequestId,
    );
    // The send's own receipt until the projection carries its input row.
    if (receipt) {
      queryClient.setQueryData(["session-input", sessionId, clientRequestId], receipt);
    }
    if (result.client_request_id && result.client_request_id !== clientRequestId) {
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? { ...pending, phase: "unknown" }
            : pending,
        ),
      );
      return { kind: "unknown", clientRequestId, error: UNCONFIRMED_DELIVERY_ERROR };
    }
    const disposition =
      result.disposition ??
      (result.outcome === "unknown" ? "unknown" : "accepted");
    if (disposition === "rejected") {
      return setRejected(
        receiptFailureText(receipt) || "Input was rejected before delivery.",
      );
    }
    if (disposition === "unknown") {
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? { ...pending, phase: "unknown" }
            : pending,
        ),
      );
      return { kind: "unknown", clientRequestId, error: UNCONFIRMED_DELIVERY_ERROR };
    }

    if (receipt) {
      const accepted = setPendingReceipt({
        ...receipt,
        turn: receipt.turn ?? result.turn,
        // The answer says sent; a receipt list read a moment before the
        // server settled it can still say delivering.
        status:
          result.outcome === "sent" && receipt.status === "delivering"
            ? "delivered"
            : receipt.status,
      });
      if (accepted.kind === "accepted") refreshAfterSend();
      return accepted;
    }
    const responseTurnPhase =
      result.turn?.is_fresh === true
        ? activeConsoleTurnPhase(result.turn.state)
        : null;
    if (responseTurnPhase) {
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? {
                ...pending,
                phase: responseTurnPhase,
                serverInputId: result.input_id ?? pending.serverInputId,
                serverLiveInputId:
                  result.live_input_id ?? pending.serverLiveInputId,
              }
            : pending,
        ),
      );
      refreshAfterSend();
      return { kind: "accepted", clientRequestId };
    }
    if (
      result.turn?.state &&
      NONTERMINAL_CONSOLE_TURN_STATES.has(result.turn.state) &&
      result.turn.is_fresh !== true
    ) {
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? {
                ...pending,
                phase: "unknown",
                serverInputId: result.input_id ?? pending.serverInputId,
                serverLiveInputId:
                  result.live_input_id ?? pending.serverLiveInputId,
                detail: STALE_CONSOLE_TURN_DETAIL,
              }
            : pending,
        ),
      );
      refreshAfterSend();
      return { kind: "accepted", clientRequestId };
    }
    if (result.outcome === "sent") {
      markInputDelivered(
        clientRequestId,
        result.input_id,
        result.live_input_id,
      );
      queryClient.setQueryData<SessionLockInfo | null>(
        ["session-lock", sessionId],
        {
          locked: true,
          holder: null,
          time_remaining_seconds: null,
          fork_available: true,
        },
      );
      refreshAfterSend();
      return { kind: "accepted", clientRequestId };
    }
    if (disposition === "accepted" && result.outcome === "unknown") {
      // The server holds the operation but cannot say it was delivered.
      // Its exact receipt keeps being polled and settles the row.
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? { ...pending, phase: "unknown" }
            : pending,
        ),
      );
      void queryClient.invalidateQueries({
        queryKey: ["session-input", sessionId, clientRequestId],
      });
      return { kind: "accepted", clientRequestId };
    }
    setPendingManagedLocalInputs((current) =>
      current.map((pending) =>
        pending.clientRequestId === clientRequestId
          ? { ...pending, phase: "unknown" }
          : pending,
      ),
    );
    return { kind: "unknown", clientRequestId, error: UNCONFIRMED_DELIVERY_ERROR };
  } catch (error) {
    const apiError =
      error && typeof error === "object"
        ? (error as { status?: unknown; body?: unknown })
        : null;
    const apiBody =
      apiError?.body && typeof apiError.body === "object"
        ? (apiError.body as { code?: unknown })
        : null;
    if (apiError?.status === 503 && apiBody?.code === "runtime_restarting") {
      return queueSendUntilHostServes(
        message,
        intent,
        attachments,
        options,
        clientRequestId,
        model,
        includeEffort ? effort : undefined,
      );
    }
    const structured = structuredInputErrorDetail(error);
    if (
      structured?.client_request_id &&
      structured.client_request_id !== clientRequestId
    ) {
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? { ...pending, phase: "unknown" }
            : pending,
        ),
      );
      return {
        kind: "unknown",
        clientRequestId,
        error: UNCONFIRMED_DELIVERY_ERROR,
      };
    }
    if (
      structured?.error_code === "idempotency_conflict" ||
      structured?.error_code === "input_conflict"
    ) {
      // The request ID already belongs to a different payload. Its receipt
      // confirms that earlier input, not this one, so this send failed.
      return setRejected(IDEMPOTENCY_CONFLICT_ERROR);
    }
    let exactReceipt: QueuedInputSummary | null = null;
    try {
      exactReceipt = await fetchSessionInput(sessionId, clientRequestId);
      queryClient.setQueryData(
        ["session-input", sessionId, clientRequestId],
        exactReceipt,
      );
    } catch {
      // The structured error or unknown outcome remains authoritative.
    }
    const messageFromServer =
      structured?.message ||
      (error instanceof Error ? error.message : "Input request failed.");
    if (intent === "steer" && structured?.error_code === "turn_ended") {
      setTurnEndedDraft({ clientRequestId, text: message, model: model ?? null });
      return setRejected(
        messageFromServer,
        exactReceipt?.status ?? structured.delivery_status,
        exactReceipt?.id ?? structured.input_id,
        exactReceipt?.live_input_id ?? structured.live_input_id,
      );
    }
    if (exactReceipt) return setPendingReceipt(exactReceipt);
    if (structured?.disposition === "rejected") {
      return setRejected(messageFromServer, structured.delivery_status);
    }
    if (structured?.disposition === "accepted") {
      const errorTurnPhase =
        structured.turn?.is_fresh === true
          ? activeConsoleTurnPhase(structured.turn.state)
          : null;
      if (errorTurnPhase) {
        setPendingManagedLocalInputs((current) =>
          current.map((pending) =>
            pending.clientRequestId === clientRequestId
              ? {
                  ...pending,
                  phase: errorTurnPhase,
                  serverInputId:
                    structured.input_id ?? pending.serverInputId,
                  serverLiveInputId:
                    structured.live_input_id ?? pending.serverLiveInputId,
                }
              : pending,
          ),
        );
        return { kind: "accepted", clientRequestId };
      }
      const errorTurnState = structured.turn?.state.toLowerCase();
      if (
        structured.delivery_status === "cancelled" ||
        errorTurnState === "cancelled"
      ) {
        setRejected(
          "Input was cancelled before completion.",
          structured.delivery_status ?? errorTurnState,
          structured.input_id,
          structured.live_input_id,
        );
        return { kind: "accepted", clientRequestId };
      }
      const terminalFailure =
        !hasUnknownDeliveryError(structured.error_code) &&
        (structured.delivery_status === "failed" ||
          errorTurnState === "failed");
      if (terminalFailure) {
        setPendingManagedLocalInputs((current) =>
          current.map((pending) =>
            pending.clientRequestId === clientRequestId
              ? {
                  ...pending,
                  phase: "failed",
                  serverInputId:
                    structured.input_id ?? pending.serverInputId,
                  serverLiveInputId:
                    structured.live_input_id ?? pending.serverLiveInputId,
                  deliveryStatus:
                    structured.delivery_status ?? errorTurnState,
                  retryable: structured.retryable === true,
                  detail: messageFromServer,
                }
              : pending,
          ),
        );
        setError(messageFromServer);
        return { kind: "accepted", clientRequestId };
      }
    }
    const attempt = options.autoRetryAttempt ?? 0;
    const retryDelay = autoRetryDelayMs(attempt, !(error instanceof TypeError));
    if (isTransientSendFailure(error, structured) && retryDelay !== null) {
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? { ...pending, phase: "submitting", detail: RECONNECTING_DETAIL }
            : pending,
        ),
      );
      const timer = setTimeout(() => {
        autoRetryTimersRef.current.delete(clientRequestId);
        void outboxActionsRef.current.retry(message, intent, attachments, {
          existingClientRequestId: clientRequestId,
          model,
          ...(includeEffort ? { effort } : {}),
          legacyModelMissing: options.legacyModelMissing,
          autoRetryAttempt: attempt + 1,
        });
      }, retryDelay);
      autoRetryTimersRef.current.set(clientRequestId, timer);
      return { kind: "accepted", clientRequestId };
    }
    setPendingManagedLocalInputs((current) =>
      current.map((pending) =>
        pending.clientRequestId === clientRequestId
          ? { ...pending, phase: "unknown", detail: messageFromServer }
          : pending,
      ),
    );
    return { kind: "unknown", clientRequestId, error: UNCONFIRMED_DELIVERY_ERROR };
  } finally {
    postsInFlightRef.current.delete(clientRequestId);
    const endedAt = Date.now();
    setPendingManagedLocalInputs((current) =>
      current.map((pending) =>
        pending.clientRequestId === clientRequestId
          ? { ...pending, attemptEndedAt: endedAt }
          : pending,
      ),
    );
    setIsSubmitting(false);
  }
}
