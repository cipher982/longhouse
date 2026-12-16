import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type Dispatch,
  type SetStateAction,
} from "react";
import { useQueryClient } from "@tanstack/react-query";
import {
  cancelSessionInput,
  interruptConsoleTurn,
  interruptLiveSession,
  type QueuedInputSummary,
  type SessionInputIntent,
  type SessionLockInfo,
} from "@/shared/api/index";
import { refreshAgentSessionProjectionTail } from "@/shared/api/useAgentSessions";
import { HOST_LINK_COPY } from "@/shared/hostLink/copy";
import { hostLinkStore } from "@/shared/hostLink/store";
import { parseUTC } from "@/shared/lib/dateUtils";
import type { TimelineItem } from "@/shared/session/model";
import type { OutboxEntry } from "../OutboxRow";
import { buildOutboxEntries, type OutboxActionHandlers } from "./buildOutboxEntries";
import {
  clearInputOutbox,
  dismissInputReceipt,
  retainDeliveredInputOutbox,
  SEND_SAFETY_READ_MS,
  setInputWaitingForHostUpdate,
  summarizeInputAttachments,
  type ManagedSendOptions,
  type ManagedSendResult,
  type PendingManagedLocalInput,
  type TurnEndedDraft,
} from "./inputOutboxStorage";
import { sendManagedLocalInput } from "./sendManagedInput";
import { useSessionInputQueries } from "./useSessionInputQueries";
import type { SessionChatTarget } from "./SessionChat";

interface UseManagedLocalOutboxOptions {
  session: SessionChatTarget;
  /** The machine this session runs on, as the composer names it. */
  machineName: string | null;
  isManagedLocal: boolean;
  isComposerDisabled: boolean;
  isSessionExecuting: boolean;
  windowActivity: "focused" | "ambient" | "hidden";
  timelineItems: TimelineItem[] | undefined;
  streamConnected: boolean;
  selectedModel: string;
  selectedModelExplicit?: boolean;
  selectedEffort?: string | null;
  selectedEffortExplicit?: boolean;
  isSubmitting: boolean;
  setIsSubmitting: Dispatch<SetStateAction<boolean>>;
  onSelectedModelChange: (model: string) => void;
  onSelectedEffortChange: (effort: string | null) => void;
  setDraft: (value: string) => void;
  restoreAttachments: (attachments: { blob: Blob; filename: string }[]) => void;
  setEditingPendingId: Dispatch<SetStateAction<string | null>>;
  setError: Dispatch<SetStateAction<string | null>>;
  onOutboxChange: (entries: OutboxEntry[]) => void;
}

export function useManagedLocalOutbox({
  session,
  machineName,
  isManagedLocal,
  isComposerDisabled,
  isSessionExecuting,
  windowActivity,
  timelineItems,
  streamConnected,
  selectedModel,
  selectedModelExplicit = false,
  selectedEffort = null,
  selectedEffortExplicit = false,
  isSubmitting,
  setIsSubmitting,
  onSelectedModelChange,
  onSelectedEffortChange,
  setDraft,
  restoreAttachments,
  setEditingPendingId,
  setError,
  onOutboxChange,
}: UseManagedLocalOutboxOptions) {
  const queryClient = useQueryClient();
  const [isInterrupting, setIsInterrupting] = useState(false);
  const [pendingManagedLocalInputs, setPendingManagedLocalInputs] = useState<
    PendingManagedLocalInput[]
  >([]);
  // Offer an explicit "Follow up instead" fallback instead of silently remapping
  // the user's original steer intent.
  const [turnEndedDraft, setTurnEndedDraft] =
    useState<TurnEndedDraft | null>(null);

  const ownsManagedInputs =
    isManagedLocal ||
    session.session_state?.control?.ownership === "owned" ||
    pendingManagedLocalInputs.length > 0;

  // Automatic re-sends belong to this mounted view; a remount rehydrates the
  // stored operation instead.
  const autoRetryTimersRef = useRef(
    new Map<string, ReturnType<typeof setTimeout>>(),
  );
  useEffect(() => {
    const timers = autoRetryTimersRef.current;
    return () => {
      for (const timer of timers.values()) clearTimeout(timer);
      timers.clear();
    };
  }, []);

  const hostResumeRetryWaitersRef = useRef(
    new Map<string, (() => void) | null>(),
  );
  useEffect(() => {
    const waiters = hostResumeRetryWaitersRef.current;
    return () => {
      for (const cancel of waiters.values()) cancel?.();
      waiters.clear();
    };
  }, [session.id]);

  // A send whose POST is still out: its own answer will say what happened,
  // so its receipt is not polled meanwhile.
  const postsInFlightRef = useRef(new Set<string>());

  const {
    loaded,
    isSendLocked,
    followUpsFull,
    receiptRows,
    refetchQueuedInputs,
  } = useSessionInputQueries({
    sessionId: session.id,
    ownsManagedInputs,
    isSessionExecuting,
    windowActivity,
    timelineItems,
    pendingManagedLocalInputs,
    setPendingManagedLocalInputs,
    postsInFlightRef,
    autoRetryTimersRef,
    hostResumeRetryWaitersRef,
    setError,
  });

  const refreshCurrentSessionWorkspace = useCallback(async () => {
    await Promise.all([
      refreshAgentSessionProjectionTail(queryClient, session.id),
      queryClient.invalidateQueries({ queryKey: ["session-inputs", session.id] }),
      queryClient.invalidateQueries({ queryKey: ["session-input", session.id] }),
      queryClient.invalidateQueries({ queryKey: ["agent-sessions"] }),
    ]);
  }, [queryClient, session.id]);

  // After a send the server wakes the live stream (its runtime state, then the
  // ingested rows), so a connected page needs no read of its own; the POST
  // answer already put the receipt in the cache. Without a live stream, read.
  // The fanout drops a wake when a subscriber's queue is full, so a connected
  // page still reads the transcript's newest rows once, a few seconds on
  // (a delta read: usually one small request, off the path that paints).
  const streamConnectedRef = useRef(streamConnected);
  streamConnectedRef.current = streamConnected;
  const safetyReadRef = useRef<number | null>(null);
  useEffect(
    () => () => {
      if (safetyReadRef.current !== null) window.clearTimeout(safetyReadRef.current);
    },
    [],
  );
  const refreshAfterSend = useCallback(() => {
    if (!streamConnectedRef.current) {
      void refreshCurrentSessionWorkspace();
      return;
    }
    if (safetyReadRef.current !== null) window.clearTimeout(safetyReadRef.current);
    safetyReadRef.current = window.setTimeout(() => {
      safetyReadRef.current = null;
      void refreshAgentSessionProjectionTail(queryClient, session.id);
    }, SEND_SAFETY_READ_MS);
  }, [queryClient, refreshCurrentSessionWorkspace, session.id]);

  // Server confirmation releases attachment bytes; the identity-bound summary
  // remains durable until the transcript exposes the same operation.
  const markInputDelivered = useCallback(
    (
      clientRequestId: string,
      serverInputId: number | null | undefined,
      serverLiveInputId?: string | null,
    ) => {
      retainDeliveredInputOutbox(session.id, clientRequestId);
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId &&
          pending.phase !== "delivered"
            ? {
                ...pending,
                phase: "delivered",
                attachments: [],
                attachmentSummaries:
                  pending.attachmentSummaries ??
                  summarizeInputAttachments(pending.attachments),
                serverInputId: serverInputId ?? pending.serverInputId,
                serverLiveInputId:
                  serverLiveInputId ?? pending.serverLiveInputId,
              }
            : pending,
        ),
      );
    },
    [session.id],
  );

  const outboxActionsRef = useRef<OutboxActionHandlers>({
    retry: async () => ({ kind: "unknown", clientRequestId: "", error: "" }),
    cancel: async () => undefined,
    followUpInstead: async () => undefined,
    edit: () => undefined,
    discard: () => undefined,
    retryReceipt: async () => undefined,
    retryFailedPending: async () => undefined,
  });
  const retryingIdsRef = useRef(new Set<string>());

  const queueSendUntilHostServes = useCallback(
    (
      message: string,
      intent: SessionInputIntent,
      attachments: { blob: Blob; filename: string }[],
      options: ManagedSendOptions,
      clientRequestId: string,
      model: string | null | undefined,
      effort?: string | null,
    ): ManagedSendResult => {
      setInputWaitingForHostUpdate(session.id, clientRequestId, true);
      setPendingManagedLocalInputs((current) =>
        current.map((pending) =>
          pending.clientRequestId === clientRequestId
            ? {
                ...pending,
                phase: "submitting",
                detail: HOST_LINK_COPY.sendQueued,
              }
            : pending,
        ),
      );
      setError(null);

      if (!hostResumeRetryWaitersRef.current.has(clientRequestId)) {
        const cancel = hostLinkStore.waitForServing(() => {
          hostResumeRetryWaitersRef.current.set(clientRequestId, null);
          void outboxActionsRef.current.retry(message, intent, attachments, {
            existingClientRequestId: clientRequestId,
            model,
            ...(effort !== undefined ? { effort } : {}),
            legacyModelMissing: options.legacyModelMissing,
          });
        });
        hostResumeRetryWaitersRef.current.set(clientRequestId, cancel);
      }

      return { kind: "accepted", clientRequestId };
    },
    [session.id, setError],
  );

  const handleManagedLocalSend = useCallback(
    (
      message: string,
      intent: SessionInputIntent = "auto",
      attachments: { blob: Blob; filename: string }[] = [],
      options: ManagedSendOptions = {},
    ): Promise<ManagedSendResult> =>
      sendManagedLocalInput(
        {
          sessionId: session.id,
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
        },
        message,
        intent,
        attachments,
        options,
      ),
    [
      markInputDelivered,
      queryClient,
      queueSendUntilHostServes,
      refreshAfterSend,
      selectedEffort,
      selectedEffortExplicit,
      selectedModel,
      selectedModelExplicit,
      session.id,
      setError,
      setIsSubmitting,
    ],
  );

  const handleCancelQueuedInput = useCallback(
    async (input: QueuedInputSummary) => {
      try {
        await cancelSessionInput(session.id, input);
        const clientRequestId = input.client_request_id;
        if (clientRequestId) {
          setPendingManagedLocalInputs((current) =>
            current.map((pending) =>
              pending.clientRequestId === clientRequestId
                ? {
                    ...pending,
                    detail: "Cancellation requested; awaiting confirmation.",
                  }
                : pending,
            ),
          );
          void queryClient.invalidateQueries({
            queryKey: ["session-input", session.id, clientRequestId],
          });
        }
        void refetchQueuedInputs();
      } catch (e) {
        setError(
          e instanceof Error ? e.message : "Could not cancel queued input",
        );
      }
    },
    [queryClient, refetchQueuedInputs, session.id, setError],
  );

  const handleInterrupt = useCallback(async () => {
    if (
      !isManagedLocal ||
      isInterrupting ||
      session.session_state.control.actions.interrupt.state !== "available"
    )
      return;
    setIsInterrupting(true);
    setError(null);
    try {
      await (session.session_state.mode === "console"
        ? interruptConsoleTurn(session.id)
        : interruptLiveSession(session.id));
      queryClient.setQueryData<SessionLockInfo | null>(
        ["session-lock", session.id],
        {
          locked: false,
          holder: null,
          time_remaining_seconds: null,
          fork_available: false,
        },
      );
      await refreshCurrentSessionWorkspace();
    } catch (e) {
      setError(
        e instanceof Error ? e.message : "Could not interrupt running turn",
      );
    } finally {
      setIsInterrupting(false);
    }
  }, [
    isInterrupting,
    isManagedLocal,
    queryClient,
    refreshCurrentSessionWorkspace,
    session.id,
    session.session_state,
    setError,
  ]);

  const handleFollowUpInsteadAfterTurnEnded = useCallback(async () => {
    const draft = turnEndedDraft;
    if (!draft) return;
    setError(null);
    await handleManagedLocalSend(draft.text, "follow_up", [], {
      model: draft.model,
      replacementClientRequestId: draft.clientRequestId,
      onPersisted: () =>
        setTurnEndedDraft((current) =>
          current?.clientRequestId === draft.clientRequestId ? null : current,
        ),
    });
  }, [turnEndedDraft, handleManagedLocalSend, setError]);

  // A failed receipt has no local pending row to read its bytes from (a
  // reload, another tab or the new-session composer dropped them), so its
  // images come back from the owner-authenticated URLs the receipt serves.
  // A send under the old id would hit the server's terminal receipt instead
  // of the provider, so this is a fresh send and the old row is dismissed.
  const handleRetryFailedReceipt = useCallback(
    async (row: QueuedInputSummary) => {
      const clientRequestId = row.client_request_id;
      if (!clientRequestId) return;
      if (retryingIdsRef.current.has(clientRequestId)) return;
      retryingIdsRef.current.add(clientRequestId);
      setError(null);
      try {
        let attachments =
          pendingManagedLocalInputs.find(
            (pending) => pending.clientRequestId === clientRequestId,
          )?.attachments ?? [];
        const receiptAttachments = row.attachments ?? [];
        if (attachments.length === 0 && receiptAttachments.length > 0) {
          const recovered: { blob: Blob; filename: string }[] = [];
          let recoverable = true;
          for (const attachment of receiptAttachments) {
            if (!attachment.url) {
              recoverable = false;
              break;
            }
            try {
              const response = await fetch(attachment.url, {
                credentials: "same-origin",
              });
              if (!response.ok) {
                recoverable = false;
                break;
              }
              recovered.push({
                blob: await response.blob(),
                filename: attachment.filename,
              });
            } catch {
              recoverable = false;
              break;
            }
          }
          if (!recoverable) {
            setError(
              "The images on this message could not be restored, so it was not sent again. Send it again with its images attached.",
            );
            return;
          }
          attachments = recovered;
        }
        await handleManagedLocalSend(
          row.text,
          row.intent === "steer" ? "auto" : row.intent,
          attachments,
          { replacementClientRequestId: clientRequestId },
        );
      } finally {
        retryingIdsRef.current.delete(clientRequestId);
      }
    },
    [
      handleManagedLocalSend,
      pendingManagedLocalInputs,
      setError,
    ],
  );

  // The same fresh send as a failed receipt, with the bytes this tab still
  // holds: the old request id already belongs to a terminal failure, so a
  // same-id resend would be answered with that failure instead of delivered.
  const handleRetryFailedPending = useCallback(
    async (pending: PendingManagedLocalInput) => {
      if (retryingIdsRef.current.has(pending.clientRequestId)) return;
      retryingIdsRef.current.add(pending.clientRequestId);
      setError(null);
      try {
        await handleManagedLocalSend(
          pending.text,
          pending.intent === "steer" ? "auto" : pending.intent,
          pending.attachments,
          {
            replacementClientRequestId: pending.clientRequestId,
            model: pending.model,
            ...(Object.prototype.hasOwnProperty.call(pending, "effort")
              ? { effort: pending.effort ?? null }
              : {}),
            legacyModelMissing: pending.legacyModelMissing,
          },
        );
      } finally {
        retryingIdsRef.current.delete(pending.clientRequestId);
      }
    },
    [handleManagedLocalSend, setError],
  );

  const handleDiscardPending = useCallback(
    (clientRequestId: string) => {
      hostResumeRetryWaitersRef.current.get(clientRequestId)?.();
      hostResumeRetryWaitersRef.current.delete(clientRequestId);
      const resend = autoRetryTimersRef.current.get(clientRequestId);
      if (resend !== undefined) clearTimeout(resend);
      autoRetryTimersRef.current.delete(clientRequestId);
      try {
        dismissInputReceipt(session.id, clientRequestId);
      } catch {
        setError("Could not save this dismissal; the input remains available.");
        return;
      }
      clearInputOutbox(session.id, clientRequestId);
      setPendingManagedLocalInputs((current) =>
        current.filter((pending) => pending.clientRequestId !== clientRequestId),
      );
      setEditingPendingId((current) =>
        current === clientRequestId ? null : current,
      );
      void queryClient.removeQueries({
        queryKey: ["session-input", session.id, clientRequestId],
      });
    },
    [queryClient, session.id, setEditingPendingId, setError],
  );

  const handleEditPending = useCallback(
    (pending: PendingManagedLocalInput) => {
      hostResumeRetryWaitersRef.current.get(pending.clientRequestId)?.();
      hostResumeRetryWaitersRef.current.delete(pending.clientRequestId);
      setInputWaitingForHostUpdate(session.id, pending.clientRequestId, false);
      setEditingPendingId(pending.clientRequestId);
      setDraft(pending.text);
      if (!pending.legacyModelMissing) {
        onSelectedModelChange(pending.model ?? "");
      }
      if (pending.effort !== undefined) {
        onSelectedEffortChange(pending.effort ?? null);
      }
      restoreAttachments(pending.attachments);
      setError(null);
    },
    [
      onSelectedEffortChange,
      onSelectedModelChange,
      restoreAttachments,
      session.id,
      setDraft,
      setEditingPendingId,
      setError,
    ],
  );

  // Actions go through a ref so the reported entries only change when what
  // the user sees changes, not whenever a handler closure is rebuilt.
  outboxActionsRef.current = {
    retry: handleManagedLocalSend,
    cancel: handleCancelQueuedInput,
    followUpInstead: handleFollowUpInsteadAfterTurnEnded,
    edit: handleEditPending,
    discard: handleDiscardPending,
    retryReceipt: handleRetryFailedReceipt,
    retryFailedPending: handleRetryFailedPending,
  };

  useEffect(() => {
    for (const pending of pendingManagedLocalInputs) {
      if (
        pending.phase !== "submitting" ||
        pending.detail !== HOST_LINK_COPY.sendQueued ||
        hostResumeRetryWaitersRef.current.has(pending.clientRequestId)
      ) {
        continue;
      }
      const cancel = hostLinkStore.waitForServing(() => {
        hostResumeRetryWaitersRef.current.set(pending.clientRequestId, null);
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
        );
      });
      hostResumeRetryWaitersRef.current.set(pending.clientRequestId, cancel);
    }
  }, [pendingManagedLocalInputs]);

  const dismissTurnEndedDraft = useCallback(() => setTurnEndedDraft(null), []);

  // The running turn's start: a queued Console send belongs where the turn
  // actually began, not where it was typed. `run.started_at` is the active
  // Console run; `turn.started_at` covers the session's own turn clock.
  const turnStartedAt = useMemo(() => {
    let latest: string | null = null;
    let latestMs = Number.NEGATIVE_INFINITY;
    for (const value of [
      session.session_state.run?.started_at,
      session.session_state.turn?.started_at,
    ]) {
      if (!value) continue;
      const ms = parseUTC(value).getTime();
      if (Number.isFinite(ms) && ms > latestMs) {
        latest = value;
        latestMs = ms;
      }
    }
    return latest;
  }, [session.session_state.run?.started_at, session.session_state.turn?.started_at]);

  const outboxEntries = useMemo<OutboxEntry[]>(
    () =>
      buildOutboxEntries({
        sessionId: session.id,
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
        onDismissTurnEndedDraft: dismissTurnEndedDraft,
        machineName,
        turnStartedAt,
      }),
    [
      dismissTurnEndedDraft,
      isComposerDisabled,
      isManagedLocal,
      isSessionExecuting,
      isSubmitting,
      loaded,
      ownsManagedInputs,
      pendingManagedLocalInputs,
      receiptRows,
      machineName,
      session.id,
      turnEndedDraft,
      turnStartedAt,
    ],
  );
  // A Console turn is starting its provider for one of these sends: the
  // agent's side says so until the provider holds the message.
  const providerStarting = outboxEntries.some((entry) => entry.starting === true);

  // Before paint, so the transcript shows a send in the same frame the
  // composer clears instead of one frame later.
  useLayoutEffect(() => {
    onOutboxChange(outboxEntries);
  }, [onOutboxChange, outboxEntries]);
  useEffect(() => () => onOutboxChange([]), [onOutboxChange]);

  const hostUpdateQueued = pendingManagedLocalInputs.some(
    (pending) =>
      pending.phase === "submitting" &&
      pending.detail === HOST_LINK_COPY.sendQueued,
  );

  return {
    providerStarting,
    isSendLocked,
    followUpsFull,
    isInterrupting,
    hasTurnEndedDraft: Boolean(turnEndedDraft),
    hostUpdateQueued,
    handleManagedLocalSend,
    handleInterrupt,
  };
}
