import { useEffect, useMemo, useRef, type Dispatch, type RefObject, type SetStateAction } from "react";
import { useQueries, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  fetchSessionInput,
  fetchSessionInputs,
  fetchSessionLockStatus,
  type QueuedInputSummary,
  type SessionLockInfo,
} from "@/shared/api/index";
import { HOST_LINK_COPY } from "@/shared/hostLink/copy";
import type { TimelineItem } from "@/shared/session/model";
import { rememberSendPreviews } from "./sendPreviews";
import {
  failedBeforeRecorded,
  isSettledDelivery,
  loadedTranscript,
} from "./unrecordedInputs";
import {
  ACCEPTED_INPUT_PHASES,
  activeConsoleTurnPhase,
  ATTACHMENTS_LOST_DETAIL,
  clearInputOutbox,
  durableSubmittedInputRowId,
  gaveUpWithoutAnswer,
  hasUnknownDeliveryError,
  inTranscript,
  isEndedTurnSteer,
  loadInputOutboxes,
  NONTERMINAL_CONSOLE_TURN_STATES,
  NOT_SENT_DETAIL,
  NOT_SENT_STATUS,
  readDismissedInputIds,
  receiptFailureText,
  retainDeliveredInputOutbox,
  STALE_CONSOLE_TURN_DETAIL,
  stoppedAfterDelivery,
  summarizeInputAttachments,
  type PendingManagedLocalInput,
} from "./inputOutboxStorage";

interface UseSessionInputQueriesOptions {
  sessionId: string;
  ownsManagedInputs: boolean;
  isSessionExecuting: boolean;
  windowActivity: "focused" | "ambient" | "hidden";
  timelineItems: TimelineItem[] | undefined;
  pendingManagedLocalInputs: PendingManagedLocalInput[];
  setPendingManagedLocalInputs: Dispatch<SetStateAction<PendingManagedLocalInput[]>>;
  postsInFlightRef: RefObject<Set<string>>;
  autoRetryTimersRef: RefObject<Map<string, ReturnType<typeof setTimeout>>>;
  hostResumeRetryWaitersRef: RefObject<Map<string, (() => void) | null>>;
  setError: Dispatch<SetStateAction<string | null>>;
}

export function useSessionInputQueries({
  sessionId,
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
}: UseSessionInputQueriesOptions) {
  const queryClient = useQueryClient();

  const pendingOutboxSessionRef = useRef<string | null>(null);
  useEffect(() => {
    let mounted = true;
    const sessionChanged = pendingOutboxSessionRef.current !== sessionId;

    // Clear the previous session before reading the new scoped outbox. The
    // load is intentionally tied to the transition itself so an empty pending
    // list cannot suppress first-mount/reload hydration. React may invoke an
    // effect setup twice in development; the second setup must still hydrate.
    if (sessionChanged) {
      pendingOutboxSessionRef.current = sessionId;
      setPendingManagedLocalInputs([]);
    }
    void loadInputOutboxes(sessionId)
      .then((stored) => {
        if (!mounted || stored.length === 0) return;
        const recovered: PendingManagedLocalInput[] = stored.map(
          ({ metadata, attachments, attachmentsLost }) => {
            const waitingForHostUpdate =
              !metadata.deliveryConfirmed &&
              metadata.waitingForHostUpdate === true &&
              !attachmentsLost;
            return {
              text: metadata.text,
              clientRequestId: metadata.clientRequestId,
              sentAt: new Date(
                Number.isFinite(metadata.createdAt) ? metadata.createdAt : Date.now(),
              ).toISOString(),
              serverInputId: null,
              serverLiveInputId: null,
              intent: metadata.intent,
              model: metadata.model,
              ...(Object.prototype.hasOwnProperty.call(metadata, "effort")
                ? { effort: metadata.effort }
                : {}),
              legacyModelMissing: !Object.prototype.hasOwnProperty.call(metadata, "model"),
              attachments,
              attachmentSummaries: metadata.attachments.map((attachment) => ({
                filename: attachment.filename,
                mimeType: attachment.type || null,
                byteSize: attachment.size,
              })),
              phase: metadata.deliveryConfirmed
                ? "delivered"
                : waitingForHostUpdate
                  ? "submitting"
                  : "unknown",
              attachmentsLost,
              // Nothing of this page's is in flight after a reload, so a read
              // that finds no record means Longhouse never got it.
              attemptEndedAt: Date.now(),
              detail: attachmentsLost
                ? ATTACHMENTS_LOST_DETAIL
                : waitingForHostUpdate
                  ? HOST_LINK_COPY.sendQueued
                  : undefined,
            };
          },
        );
        // A send restored after a reload brings its images' bytes back.
        for (const pending of recovered) {
          rememberSendPreviews(
            pending.clientRequestId,
            pending.attachments.map((attachment) => attachment.blob),
          );
        }
        setPendingManagedLocalInputs(recovered);
      })
      .catch((storageError) => {
        if (mounted) {
          setError(
            storageError instanceof Error
              ? storageError.message
              : "Could not recover the stored input",
          );
        }
      });
    return () => {
      mounted = false;
    };
  }, [sessionId, setError, setPendingManagedLocalInputs]);

  // What the loaded rows show of the sends: which events and request ids,
  // and the newest saved row's time (see transcriptShowsSend).
  const loaded = useMemo(() => loadedTranscript(timelineItems), [timelineItems]);

  useEffect(() => {
    if (pendingManagedLocalInputs.length === 0 || !timelineItems) return;
    const resolvedIds = pendingManagedLocalInputs
      .filter((pending) => ACCEPTED_INPUT_PHASES.has(pending.phase))
      .filter((pending) => durableSubmittedInputRowId(timelineItems, pending) != null)
      .map((pending) => pending.clientRequestId);
    if (resolvedIds.length === 0) return;
    for (const clientRequestId of resolvedIds) {
      clearInputOutbox(sessionId, clientRequestId);
    }
    setPendingManagedLocalInputs((current) =>
      current.filter((pending) => !resolvedIds.includes(pending.clientRequestId)),
    );
  }, [pendingManagedLocalInputs, sessionId, setPendingManagedLocalInputs, timelineItems]);

  const lockStatusQuery = useQuery<SessionLockInfo | null>({
    queryKey: ["session-lock", sessionId],
    queryFn: async () => {
      try {
        return await fetchSessionLockStatus(sessionId);
      } catch {
        return null;
      }
    },
    enabled: Boolean(sessionId),
    retry: false,
    refetchOnWindowFocus: false,
    refetchInterval: (query) => {
      if (windowActivity === "hidden" || !query.state.data?.locked) return false;
      return windowActivity === "ambient" ? 10_000 : 2_000;
    },
    staleTime: 15_000,
  });

  const lockInfo = useMemo(
    () =>
      lockStatusQuery.data
        ? {
            locked: lockStatusQuery.data.locked,
          }
        : null,
    [lockStatusQuery.data],
  );
  const isSendLocked = Boolean(lockInfo?.locked) || isSessionExecuting;

  const queuedInputsQuery = useQuery<QueuedInputSummary[]>({
    queryKey: ["session-inputs", sessionId],
    queryFn: async () => {
      try {
        return await fetchSessionInputs(sessionId);
      } catch {
        return [];
      }
    },
    enabled: Boolean(sessionId) && ownsManagedInputs,
    retry: false,
    refetchOnWindowFocus: false,
    refetchInterval: (query) => {
      if (windowActivity === "hidden") return false;
      const rows = query.state.data ?? [];
      const active = rows.some((row) => {
        if (inTranscript(row)) return false;
        const turnState = row.turn?.state;
        if (turnState && NONTERMINAL_CONSOLE_TURN_STATES.has(turnState)) {
          return row.turn?.is_fresh === true;
        }
        return row.status === "queued" || row.status === "delivering";
      });
      if (!active) return false;
      return windowActivity === "ambient" ? 10_000 : 2_000;
    },
    staleTime: 10_000,
  });

  // A turn another client started (the phone, the CLI, another tab) is not in
  // the receipts this page read before it, and nothing above polls an empty
  // list: its prompt showed nowhere until the transcript wrote it, which OMP
  // does for a new session only when the first turn ends (2026-12-09). Read
  // the receipts again when the session starts running.
  useEffect(() => {
    if (!isSessionExecuting || !ownsManagedInputs || !sessionId) return;
    void queryClient.invalidateQueries({ queryKey: ["session-inputs", sessionId] });
  }, [isSessionExecuting, ownsManagedInputs, queryClient, sessionId]);

  const hasDeliveredLocalInput = pendingManagedLocalInputs.some((pending) =>
    ACCEPTED_INPUT_PHASES.has(pending.phase),
  );
  useEffect(() => {
    if (!hasDeliveredLocalInput || !timelineItems?.length) return;
    const refresh = setTimeout(() => {
      void queryClient.invalidateQueries({
        queryKey: ["session-inputs", sessionId],
      });
      void queryClient.invalidateQueries({
        queryKey: ["session-input", sessionId],
      });
    }, 250);
    return () => clearTimeout(refresh);
  }, [hasDeliveredLocalInput, queryClient, sessionId, timelineItems]);

  const exactInputQueries = useQueries({
    queries: pendingManagedLocalInputs.map((pending) => ({
      queryKey: ["session-input", sessionId, pending.clientRequestId],
      queryFn: () => fetchSessionInput(sessionId, pending.clientRequestId),
      enabled:
        Boolean(sessionId) &&
        ownsManagedInputs &&
        pending.phase !== "failed" &&
        !postsInFlightRef.current.has(pending.clientRequestId) &&
        // Delivered, and the POST answer already listed its receipt.
        !(
          pending.phase === "delivered" &&
          (queuedInputsQuery.data ?? []).some(
            (row) => row.client_request_id === pending.clientRequestId,
          )
        ),
      refetchOnWindowFocus: false,
      staleTime: 1_000,
      refetchInterval: (query: { state: { data: unknown } }) => {
        if (windowActivity === "hidden" || pending.phase === "delivered") return false;
        const pollMs = windowActivity === "ambient" ? 10_000 : 2_000;
        const row = query.state.data as QueuedInputSummary | null | undefined;
        const turnState = row?.turn?.state;
        // A stale turn or an unanswered send can still settle (a late echo
        // links it as delivered), so it is read slowly, never abandoned.
        const unsettled =
          (turnState && NONTERMINAL_CONSOLE_TURN_STATES.has(turnState) && row?.turn?.is_fresh !== true) ||
          gaveUpWithoutAnswer(row);
        return unsettled ? Math.max(pollMs, 10_000) : pollMs;
      },
    })),
  });

  // useQueries returns fresh result arrays on render. Cache this lookup by
  // receipt facts so the parent outbox callback doesn't turn a state update
  // into an effect loop.
  const exactInputRowsKey = JSON.stringify(
    exactInputQueries.map((query, index) => {
      const row = query.data as QueuedInputSummary | null | undefined;
      return [
        pendingManagedLocalInputs[index]?.clientRequestId ?? null,
        row?.client_request_id ?? null,
        row?.id ?? null,
        row?.live_input_id ?? null,
        row?.durable_event_id ?? null,
        row?.status ?? null,
        row?.disposition ?? null,
        row?.delivery_status ?? null,
        row?.last_error ?? null,
        row?.turn?.turn_id ?? null,
        row?.turn?.run_id ?? null,
        row?.turn?.state ?? null,
        row?.turn?.is_fresh ?? null,
      ];
    }),
  );
  // A send's own receipt (polled by request id), kept only where it is the
  // freshest copy: when the list was read more recently and holds the
  // receipt, the listed copy wins everywhere it is read.
  const listedReadAt = queuedInputsQuery.dataUpdatedAt;
  const exactReadAt = new Map<string, number>();
  exactInputQueries.forEach((query, index) => {
    const clientRequestId = pendingManagedLocalInputs[index]?.clientRequestId;
    if (clientRequestId && query.data) exactReadAt.set(clientRequestId, query.dataUpdatedAt);
  });
  const exactReadAtKey = JSON.stringify([...exactReadAt]);
  // Sends the server has no record of, and when that was read.
  const exactMissingAt = new Map<string, number>();
  exactInputQueries.forEach((query, index) => {
    const clientRequestId = pendingManagedLocalInputs[index]?.clientRequestId;
    if (clientRequestId && query.isSuccess && query.data == null) {
      exactMissingAt.set(clientRequestId, query.dataUpdatedAt);
    }
  });
  const exactMissingAtKey = JSON.stringify([...exactMissingAt]);
  const exactInputRows = useMemo(() => {
    const rows = new Map<string, QueuedInputSummary>();
    const readAt = new Map<string, number>(JSON.parse(exactReadAtKey) as [string, number][]);
    const listedIds = new Set((queuedInputsQuery.data ?? []).map((row) => row.client_request_id));
    exactInputQueries.forEach((query, index) => {
      const row = query.data;
      const clientRequestId = pendingManagedLocalInputs[index]?.clientRequestId;
      if (!row || !clientRequestId) return;
      if (listedIds.has(clientRequestId) && (readAt.get(clientRequestId) ?? 0) < listedReadAt) return;
      rows.set(clientRequestId, row);
    });
    return rows;
    // exactInputRowsKey stands for the exact queries' rows.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [exactInputRowsKey, exactReadAtKey, listedReadAt, pendingManagedLocalInputs, queuedInputsQuery.data]);

  useEffect(() => {
    const listed = queuedInputsQuery.data ?? [];
    const linkedIds = pendingManagedLocalInputs
      .filter((pending) => ACCEPTED_INPUT_PHASES.has(pending.phase))
      .filter((pending) => {
        const listedReceipt = listed.find(
          (row) => row.client_request_id === pending.clientRequestId,
        );
        const receipt =
          exactInputRows.get(pending.clientRequestId) ?? listedReceipt;
        // The transcript has it, or its delivery settled and the served
        // receipt list now carries it: either way the server's record owns
        // the row from here, for this browser and every other client alike.
        return (
          inTranscript(receipt) ||
          loaded.requestIds.has(pending.clientRequestId) ||
          (pending.phase === "delivered" &&
            listedReceipt?.created_at != null &&
            isSettledDelivery(listedReceipt) &&
            !failedBeforeRecorded(listedReceipt))
        );
      })
      .map((pending) => pending.clientRequestId);
    if (linkedIds.length === 0) return;
    // The receipt row takes over from the pending row in this same render.
    // Give the receipt list the freshest copy (the exact poll often answers
    // first) so the row does not fall back to an older state for a frame.
    const fresher = linkedIds
      .map((clientRequestId) => exactInputRows.get(clientRequestId))
      .filter((row): row is QueuedInputSummary => Boolean(row));
    if (fresher.length > 0) {
      queryClient.setQueryData<QueuedInputSummary[]>(
        ["session-inputs", sessionId],
        (current) => {
          const rows = current ?? [];
          const byId = new Map(fresher.map((row) => [row.client_request_id, row]));
          const merged = rows.map((row) => byId.get(row.client_request_id) ?? row);
          for (const row of fresher) {
            if (!rows.some((existing) => existing.client_request_id === row.client_request_id)) {
              merged.push(row);
            }
          }
          return merged;
        },
      );
    }
    for (const clientRequestId of linkedIds) {
      clearInputOutbox(sessionId, clientRequestId);
    }
    setPendingManagedLocalInputs((current) =>
      current.filter((pending) => !linkedIds.includes(pending.clientRequestId)),
    );
  }, [
    exactInputRows,
    loaded,
    pendingManagedLocalInputs,
    queryClient,
    queuedInputsQuery.data,
    sessionId,
    setPendingManagedLocalInputs,
  ]);

  useEffect(() => {
    if (pendingManagedLocalInputs.length === 0) return;
    const nextInputs = pendingManagedLocalInputs.map<PendingManagedLocalInput>(
      (pending) => {
        const receipt =
          exactInputRows.get(pending.clientRequestId) ??
          queuedInputsQuery.data?.find(
            (row) => row.client_request_id === pending.clientRequestId,
          );
        if (!receipt) {
          // This page stopped trying and a read made after that finds no
          // record: Longhouse never got it, so a same-ID Retry is safe.
          const missingAt = new Map<string, number>(
            JSON.parse(exactMissingAtKey) as [string, number][],
          ).get(pending.clientRequestId);
          const unanswered =
            pending.phase === "unknown" &&
            pending.attemptEndedAt != null &&
            missingAt != null &&
            missingAt > pending.attemptEndedAt &&
            !postsInFlightRef.current.has(pending.clientRequestId) &&
            !autoRetryTimersRef.current.has(pending.clientRequestId) &&
            !hostResumeRetryWaitersRef.current.has(pending.clientRequestId);
          return unanswered
            ? {
                ...pending,
                phase: "failed",
                deliveryStatus: NOT_SENT_STATUS,
                detail: pending.attachmentsLost
                  ? `${NOT_SENT_DETAIL}, and ${ATTACHMENTS_LOST_DETAIL}`
                  : NOT_SENT_DETAIL,
              }
            : pending;
        }

        const turnState = receipt.turn?.state;
        const completed =
          turnState === "completed" ||
          (!turnState && receipt.status === "delivered") ||
          inTranscript(receipt);
        if (completed) {
          retainDeliveredInputOutbox(sessionId, pending.clientRequestId);
          return {
            ...pending,
            phase: "delivered",
            attachments: [],
            attachmentSummaries:
              pending.attachmentSummaries ??
              summarizeInputAttachments(pending.attachments),
            serverInputId: receipt.id ?? pending.serverInputId,
            serverLiveInputId:
              receipt.live_input_id ?? pending.serverLiveInputId,
            deliveryStatus: receipt.status,
          };
        }

        const activePhase =
          receipt.turn?.is_fresh === true
            ? activeConsoleTurnPhase(turnState)
            : null;
        if (activePhase) {
          return {
            ...pending,
            phase: activePhase,
            serverInputId: receipt.id ?? pending.serverInputId,
            serverLiveInputId:
              receipt.live_input_id ?? pending.serverLiveInputId,
          };
        }
        if (hasUnknownDeliveryError(receipt.last_error)) {
          return {
            ...pending,
            serverInputId: receipt.id ?? pending.serverInputId,
            serverLiveInputId:
              receipt.live_input_id ?? pending.serverLiveInputId,
            phase: "unknown",
            deliveryStatus: receipt.status,
            detail: receiptFailureText(receipt),
          };
        }
        if (
          turnState &&
          NONTERMINAL_CONSOLE_TURN_STATES.has(turnState) &&
          receipt.turn?.is_fresh !== true
        ) {
          return {
            ...pending,
            phase: "unknown",
            serverInputId: receipt.id ?? pending.serverInputId,
            serverLiveInputId:
              receipt.live_input_id ?? pending.serverLiveInputId,
            deliveryStatus: receipt.status,
            detail: STALE_CONSOLE_TURN_DETAIL,
          };
        }
        if (stoppedAfterDelivery(receipt)) {
          return {
            ...pending,
            phase: "delivered",
            serverInputId: receipt.id ?? pending.serverInputId,
            serverLiveInputId:
              receipt.live_input_id ?? pending.serverLiveInputId,
          };
        }
        const failed =
          receipt.status === "failed" ||
          receipt.status === "cancelled" ||
          turnState === "failed" ||
          turnState === "cancelled";
        if (failed) {
          return {
            ...pending,
            phase: "failed",
            serverInputId: receipt.id ?? pending.serverInputId,
            serverLiveInputId:
              receipt.live_input_id ?? pending.serverLiveInputId,
            deliveryStatus: receipt.status ?? turnState,
            failureCode:
              receipt.last_error_code ??
              (receipt.last_error
                ? receipt.last_error.split(":", 1)[0].trim().toLowerCase()
                : null),
            detail:
              receiptFailureText(receipt) ||
              (receipt.status === "cancelled" || turnState === "cancelled"
                ? "Input was cancelled before completion."
                : "Input delivery failed."),
          };
        }
        // "Sending…" only while this page has a request out for it (or a
        // same-ID re-send or update wait scheduled). Otherwise a receipt that
        // is still delivering is Not confirmed: a request that died after
        // writing it leaves it delivering until the server's sweeper fails it.
        const stillSending =
          postsInFlightRef.current.has(pending.clientRequestId) ||
          autoRetryTimersRef.current.has(pending.clientRequestId) ||
          hostResumeRetryWaitersRef.current.has(pending.clientRequestId);
        return {
          ...pending,
          serverInputId: receipt.id ?? pending.serverInputId,
          serverLiveInputId:
            receipt.live_input_id ?? pending.serverLiveInputId,
          phase:
            receipt.status === "queued"
              ? "queued"
              : stillSending
                ? pending.phase
                : "unknown",
        };
      },
    );
    if (
      nextInputs.some(
        (pending, index) =>
          pending.phase !== pendingManagedLocalInputs[index]?.phase ||
          pending.serverInputId !==
            pendingManagedLocalInputs[index]?.serverInputId ||
          pending.serverLiveInputId !==
            pendingManagedLocalInputs[index]?.serverLiveInputId ||
          pending.detail !== pendingManagedLocalInputs[index]?.detail ||
          pending.deliveryStatus !==
            pendingManagedLocalInputs[index]?.deliveryStatus,
      )
    ) {
      setPendingManagedLocalInputs(nextInputs);
    }
  }, [
    autoRetryTimersRef,
    exactInputRows,
    exactMissingAtKey,
    hostResumeRetryWaitersRef,
    pendingManagedLocalInputs,
    postsInFlightRef,
    queuedInputsQuery.data,
    sessionId,
    setPendingManagedLocalInputs,
  ]);

  const pendingInputIds = new Set(
    pendingManagedLocalInputs.map((pending) => pending.clientRequestId),
  );
  const dismissedInputIds = readDismissedInputIds(sessionId);
  const followUpsFull =
    (queuedInputsQuery.data ?? []).filter(
      (row) =>
        row.status === "queued" &&
        row.origin !== "wake" &&
        !(row.client_request_id && pendingInputIds.has(row.client_request_id)) &&
        !(row.client_request_id && dismissedInputIds.has(row.client_request_id)) &&
        !isEndedTurnSteer(row) &&
        !inTranscript(row),
    ).length >= 5;

  // The listed receipts, with a send's own receipt in place of its listed
  // copy where that is fresher (exactInputRows holds only those).
  const receiptRows = useMemo<QueuedInputSummary[]>(() => {
    const listed = queuedInputsQuery.data ?? [];
    const merged = listed.map((row) =>
      (row.client_request_id ? exactInputRows.get(row.client_request_id) : undefined) ?? row,
    );
    const listedIds = new Set(listed.map((row) => row.client_request_id));
    for (const [clientRequestId, row] of exactInputRows) {
      if (!listedIds.has(clientRequestId)) merged.push(row);
    }
    return merged;
  }, [exactInputRows, queuedInputsQuery.data]);

  return {
    loaded,
    isSendLocked,
    followUpsFull,
    receiptRows,
    refetchQueuedInputs: queuedInputsQuery.refetch,
  };
}
