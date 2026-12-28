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
import { hostLinkStore } from "@/shared/hostLink/store";
import { rememberSendPreviews } from "./sendPreviews";
import type { OutboxActionHandlers } from "./buildOutboxEntries";
import {
  activeConsoleTurnPhase,
  autoRetryDelayMs,
  clearInputOutbox,
  dismissInputReceipt,
  hasUnknownDeliveryError,
  IDEMPOTENCY_CONFLICT_ERROR,
  isTransientSendFailure,
  newClientRequestId,
  pendingFromReceipt,
  persistInputOutbox,
  receiptDelivery,
  receiptFailureText,
  RECONNECTING_DETAIL,
  sendRequestSignal,
  setInputWaitingForHostUpdate,
  STALE_CONSOLE_TURN_DETAIL,
  structuredInputErrorDetail,
  UNCONFIRMED_DELIVERY_ERROR,
  type ManagedSendOptions,
  type ManagedSendResult,
  type PendingManagedLocalInput,
} from "./inputOutboxStorage";

interface SendManagedLocalInputContext {
  sessionId: string;
  isHelmSession: boolean;
  selectedModel: string;
  selectedModelExplicit: boolean;
  selectedEffort: string | null;
  selectedEffortExplicit: boolean;
  queryClient: QueryClient;
  postsInFlightRef: RefObject<Set<string>>;
  autoRetryTimersRef: RefObject<Map<string, ReturnType<typeof setTimeout>>>;
  outboxActionsRef: RefObject<OutboxActionHandlers>;
  setPendingManagedLocalInputs: Dispatch<SetStateAction<PendingManagedLocalInput[]>>;
  setIsSubmitting: Dispatch<SetStateAction<boolean>>;
  setError: Dispatch<SetStateAction<string | null>>;
  markInputDelivered: (
    clientRequestId: string,
    serverLiveInputId?: string | null,
  ) => void;
  refreshAfterSend: () => void;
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
    isHelmSession,
    selectedModel,
    selectedModelExplicit,
    selectedEffort,
    selectedEffortExplicit,
    queryClient,
    postsInFlightRef,
    autoRetryTimersRef,
    outboxActionsRef,
    setPendingManagedLocalInputs,
    setIsSubmitting,
    setError,
    markInputDelivered,
    refreshAfterSend,
  } = ctx;

  const clientRequestId =
    options.existingClientRequestId ?? newClientRequestId();
  // A same-ID resend replays the original request's exact payload (and must
  // match the server's idempotency digest), and control actions like End goal
  // must not consume an unsent picker pick.
  const isNewSend = !options.existingClientRequestId;
  const usePicker = isNewSend && !options.ignoreComposerConfig;
  const model = usePicker && selectedModelExplicit && !Object.hasOwn(options, "model")
    ? selectedModel.trim() || null
    : options.model;
  const effort = usePicker && selectedEffortExplicit && !Object.hasOwn(options, "effort")
    ? selectedEffort?.trim().toLowerCase() || null
    : options.effort;
  const overrides = {
    ...(model !== undefined ? { model } : {}),
    ...(effort !== undefined ? { effort } : {}),
  };
  // A new send's row appears in the same frame the composer clears; the
  // storage write follows. If the write fails, the row goes and the
  // caller puts the draft back.
  const sentAt = new Date().toISOString();
  // The row draws the images from these bytes in the frame it appears.
  rememberSendPreviews(
    clientRequestId,
    attachments.map((attachment) => attachment.blob),
  );
  const pendingFields: PendingManagedLocalInput = {
    text: message,
    clientRequestId,
    sentAt,
    serverLiveInputId: null,
    intent,
    ...(options.midTurn ? { midTurn: true } : {}),
    ...overrides,
    attachments,
    phase: "submitting",
    detail: options.autoRetryAttempt ? RECONNECTING_DETAIL : null,
  };
  // From here until its POST answers, the send's own answer is coming:
  // its receipt is not polled (the finally around the POST clears this).
  postsInFlightRef.current.add(clientRequestId);
  if (isNewSend) {
    setPendingManagedLocalInputs((current) => [...current, pendingFields]);
  }
  try {
    await persistInputOutbox(sessionId, pendingFields);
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
    } else {
      setInputWaitingForHostUpdate(sessionId, clientRequestId, false);
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId && pending.phase === "waiting_for_host"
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
  setPendingManagedLocalInputs((current) => {
    const existing = current.some(
      (pending) => pending.clientRequestId === clientRequestId,
    );
    return existing
      ? current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? { ...pendingFields, sentAt: pending.sentAt }
            : pending,
        )
      : [...current, pendingFields];
  });
  setIsSubmitting(true);

  const updatePending = (changes: Partial<PendingManagedLocalInput>) => {
    setPendingManagedLocalInputs((current) =>
      current.map((pending) =>
        pending.clientRequestId === clientRequestId
          ? {
              ...pending,
              ...changes,
              // Later replies can omit the live input ID already on the row.
              serverLiveInputId: changes.serverLiveInputId ?? pending.serverLiveInputId,
            }
          : pending,
      ),
    );
  };

  const setUnconfirmed = (): ManagedSendResult => {
    updatePending({ phase: "unknown" });
    return { kind: "unknown", clientRequestId, error: UNCONFIRMED_DELIVERY_ERROR };
  };

  const setPendingReceipt = (receipt: QueuedInputSummary): ManagedSendResult => {
    const verdict = pendingFromReceipt(receipt);
    if (verdict.phase === "delivered") {
      markInputDelivered(clientRequestId, receipt.live_input_id);
      return { kind: "accepted", clientRequestId };
    }
    // The request has answered, so this send is no longer "Sending…":
    // a receipt still delivering (or one the server could not settle)
    // is Not confirmed, with Retry, until its exact poll says more.
    const phase = verdict.phase ?? "unknown";
    const detail = verdict.phase === null ? receiptFailureText(receipt) : verdict.detail;
    updatePending({
      ...verdict,
      phase,
      serverLiveInputId: receipt.live_input_id,
      ...(verdict.phase === null || verdict.detail !== undefined ? { detail } : {}),
    });
    if (phase === "failed") setError(detail ?? "Input delivery failed.");
    if (receiptDelivery(receipt) === "unconfirmed") {
      return { kind: "unknown", clientRequestId, error: UNCONFIRMED_DELIVERY_ERROR };
    }
    return { kind: "accepted", clientRequestId };
  };

  const setRejected = (
    errorMessage: string,
    deliveryStatus?: string | null,
    serverLiveInputId?: string | null,
  ): ManagedSendResult => {
    updatePending({
      phase: "failed",
      serverLiveInputId,
      deliveryStatus: deliveryStatus ?? null,
      detail: errorMessage,
    });
    setError(errorMessage);
    return { kind: "rejected", clientRequestId, error: errorMessage };
  };

  const queueUntilHostServes = (): ManagedSendResult => {
    setInputWaitingForHostUpdate(sessionId, clientRequestId, true);
    updatePending({ phase: "waiting_for_host", detail: null });
    setError(null);
    return { kind: "accepted", clientRequestId };
  };

  try {
    const hostState = hostLinkStore.getSnapshot().state;
    if (hostState === "updating" || hostState === "slow_update") {
      return queueUntilHostServes();
    }
    const signal = sendRequestSignal();
    const payload = { text: message, intent, client_request_id: clientRequestId, ...overrides };
    const result: SessionInputResponse = attachments.length
      ? await postSessionInputMultipart(sessionId, { ...payload, attachments }, { signal })
      : await postSessionInput(sessionId, payload, { signal });
    if (result.command) {
      updatePending({ commandReply: result.command });
    }
    const receipt =
      result.receipt ??
      (result.queued ?? []).find((row) => row.client_request_id === clientRequestId);
    // The send's own receipt until the projection carries its input row.
    if (receipt) {
      queryClient.setQueryData(["session-input", sessionId, clientRequestId], receipt);
    }
    if (result.client_request_id && result.client_request_id !== clientRequestId) {
      return setUnconfirmed();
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
      return setUnconfirmed();
    }

    if (receipt) {
      const accepted = setPendingReceipt({
        ...receipt,
        turn: receipt.turn ?? result.turn,
        // The answer says sent; a receipt list read a moment before the
        // server settled it can still say delivering.
        ...(result.outcome === "sent" && receipt.status === "delivering"
          ? { status: "delivered" as const, delivery: "delivered" as const }
          : {}),
      });
      if (accepted.kind === "accepted") refreshAfterSend();
      return accepted;
    }
    const turnPhase = activeConsoleTurnPhase(result.turn?.state);
    if (turnPhase) {
      const fresh = result.turn?.is_fresh === true;
      updatePending({
        phase: fresh ? turnPhase : "unknown",
        serverLiveInputId: result.live_input_id,
        ...(!fresh ? { detail: STALE_CONSOLE_TURN_DETAIL } : {}),
      });
      refreshAfterSend();
      return { kind: "accepted", clientRequestId };
    }
    if (result.outcome === "sent") {
      markInputDelivered(clientRequestId, result.live_input_id);
      if (isHelmSession) {
        queryClient.setQueryData<SessionLockInfo | null>(
          ["session-lock", sessionId],
          {
            locked: true,
            holder: null,
            time_remaining_seconds: null,
            fork_available: true,
          },
        );
      }
      refreshAfterSend();
      return { kind: "accepted", clientRequestId };
    }
    if (disposition === "accepted" && result.outcome === "unknown") {
      // The server holds the operation but cannot say it was delivered.
      // Its exact receipt keeps being polled and settles the row.
      updatePending({ phase: "unknown" });
      void queryClient.invalidateQueries({
        queryKey: ["session-input", sessionId, clientRequestId],
      });
      return { kind: "accepted", clientRequestId };
    }
    return setUnconfirmed();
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
      return queueUntilHostServes();
    }
    const structured = structuredInputErrorDetail(error);
    if (
      structured?.client_request_id &&
      structured.client_request_id !== clientRequestId
    ) {
      return setUnconfirmed();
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
        updatePending({
          phase: errorTurnPhase,
          serverLiveInputId: structured.live_input_id,
        });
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
          structured.live_input_id,
        );
        return { kind: "accepted", clientRequestId };
      }
      const terminalFailure =
        !hasUnknownDeliveryError(structured.error_code) &&
        (structured.delivery_status === "failed" ||
          errorTurnState === "failed");
      if (terminalFailure) {
        updatePending({
          phase: "failed",
          serverLiveInputId: structured.live_input_id,
          deliveryStatus: structured.delivery_status ?? errorTurnState,
          retryable: structured.retryable === true,
          detail: messageFromServer,
        });
        setError(messageFromServer);
        return { kind: "accepted", clientRequestId };
      }
    }
    const attempt = options.autoRetryAttempt ?? 0;
    const retryDelay = autoRetryDelayMs(attempt, !(error instanceof TypeError));
    if (isTransientSendFailure(error, structured) && retryDelay !== null) {
      updatePending({ phase: "submitting", detail: RECONNECTING_DETAIL });
      const timer = setTimeout(() => {
        autoRetryTimersRef.current.delete(clientRequestId);
        void outboxActionsRef.current.retry(pendingFields, attempt + 1);
      }, retryDelay);
      autoRetryTimersRef.current.set(clientRequestId, timer);
      return { kind: "accepted", clientRequestId };
    }
    updatePending({ phase: "unknown", detail: messageFromServer });
    return { kind: "unknown", clientRequestId, error: UNCONFIRMED_DELIVERY_ERROR };
  } finally {
    postsInFlightRef.current.delete(clientRequestId);
    updatePending({ attemptEndedAt: Date.now() });
    setIsSubmitting(false);
  }
}
