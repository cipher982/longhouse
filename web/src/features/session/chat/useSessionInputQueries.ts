import { useCallback, useEffect, useMemo, useRef, type Dispatch, type RefObject, type SetStateAction } from "react";
import { useQueries, useQuery } from "@tanstack/react-query";
import {
  fetchSessionInput,
  fetchSessionLockStatus,
  type QueuedInputSummary,
  type SessionLockInfo,
} from "@/shared/api/index";
import type { TimelineItem } from "@/shared/session/model";
import type { InputRow } from "@/shared/session/model/inputRows";
import { rememberSendPreviews } from "./sendPreviews";
import { loadedSends, transcriptShowsSend } from "./unrecordedInputs";
import {
  ACCEPTED_INPUT_PHASES,
  activeConsoleTurnPhase,
  ATTACHMENTS_LOST_DETAIL,
  clearInputOutbox,
  inTranscript,
  isEndedTurnSteer,
  loadInputOutboxes,
  pendingFromReceipt,
  NOT_SENT_DETAIL,
  NOT_SENT_STATUS,
  readDismissedInputIds,
  isHeldByProvider,
  receiptDelivery,
  retainDeliveredInputOutbox,
  summarizeInputAttachments,
  type PendingManagedLocalInput,
} from "./inputOutboxStorage";

interface UseSessionInputQueriesOptions {
  sessionId: string;
  isHelmSession?: boolean;
  ownsManagedInputs: boolean;
  isSessionExecuting: boolean;
  windowActivity: "focused" | "ambient" | "hidden";
  timelineItems: TimelineItem[] | undefined;
  /** The server's input rows from the loaded projection. */
  inputRows: readonly InputRow[];
  pendingManagedLocalInputs: PendingManagedLocalInput[];
  setPendingManagedLocalInputs: Dispatch<SetStateAction<PendingManagedLocalInput[]>>;
  postsInFlightRef: RefObject<Set<string>>;
  autoRetryTimersRef: RefObject<Map<string, ReturnType<typeof setTimeout>>>;
  setError: Dispatch<SetStateAction<string | null>>;
}

export function useSessionInputQueries({
  sessionId,
  isHelmSession = false,
  ownsManagedInputs,
  isSessionExecuting,
  windowActivity,
  timelineItems,
  inputRows,
  pendingManagedLocalInputs,
  setPendingManagedLocalInputs,
  postsInFlightRef,
  autoRetryTimersRef,
  setError,
}: UseSessionInputQueriesOptions) {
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
              serverLiveInputId: null,
              intent: metadata.intent,
              ...(Object.prototype.hasOwnProperty.call(metadata, "model")
                ? { model: metadata.model }
                : {}),
              ...(Object.prototype.hasOwnProperty.call(metadata, "effort")
                ? { effort: metadata.effort }
                : {}),
              attachments,
              attachmentSummaries: metadata.attachments.map((attachment) => ({
                filename: attachment.filename,
                mimeType: attachment.type || null,
                byteSize: attachment.size,
              })),
              phase: metadata.deliveryConfirmed
                ? "delivered"
                : waitingForHostUpdate
                  ? "waiting_for_host"
                  : "unknown",
              attachmentsLost,
              // Nothing of this page's is in flight after a reload, so a read
              // that finds no record means Longhouse never got it.
              attemptEndedAt: Date.now(),
              detail: attachmentsLost ? ATTACHMENTS_LOST_DETAIL : undefined,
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
        // IndexedDB can finish after a new send has already queued or changed phase.
        setPendingManagedLocalInputs((current) => {
          const liveIds = new Set(current.map((row) => row.clientRequestId));
          return [...recovered.filter((row) => !liveIds.has(row.clientRequestId)), ...current];
        });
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

  // What the loaded rows show of the sends; `echoed`: by the request id the server stamped.
  const loaded = useMemo(() => loadedSends(timelineItems), [timelineItems]);
  const echoed = loaded.requestIds;
  // The server's own record of each input it shows, from the projection.
  const served = useMemo(
    () =>
      new Map(
        inputRows.flatMap((row) =>
          row.input.client_request_id ? [[row.input.client_request_id, row.input] as const] : [],
        ),
      ),
    [inputRows],
  );

  // Only Helm sessions acquire the server's in-memory SessionLockManager; Console
  // and Shadow sessions never lock it, so skip the extra poll on them.
  const lockStatusQuery = useQuery<SessionLockInfo | null>({
    queryKey: ["session-lock", sessionId],
    queryFn: async () => {
      try {
        return await fetchSessionLockStatus(sessionId);
      } catch {
        return null;
      }
    },
    enabled: Boolean(sessionId) && isHelmSession,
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

  const exactInputQueries = useQueries({
    queries: pendingManagedLocalInputs.map((pending) => ({
      queryKey: ["session-input", sessionId, pending.clientRequestId],
      queryFn: () => fetchSessionInput(sessionId, pending.clientRequestId),
      enabled:
        Boolean(sessionId) &&
        ownsManagedInputs &&
        pending.phase !== "failed" &&
        !postsInFlightRef.current.has(pending.clientRequestId) &&
        // The projection carries the server's record (its input row or its
        // transcript row) from here; this read only covers the gap before.
        !served.has(pending.clientRequestId) &&
        !echoed.has(pending.clientRequestId),
      refetchOnWindowFocus: false,
      staleTime: 1_000,
      refetchInterval: (query: { state: { data: unknown } }) => {
        if (windowActivity === "hidden" || pending.phase === "delivered") return false;
        const pollMs = windowActivity === "ambient" ? 10_000 : 2_000;
        const row = query.state.data as QueuedInputSummary | null | undefined;
        // A stale turn or an unanswered send can still settle (a late echo
        // links it as delivered), so it is read slowly, never abandoned.
        const delivery = receiptDelivery(row);
        const unsettled = delivery === "stale" || delivery === "unconfirmed";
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
        row?.delivery ?? null,
        row?.turn?.turn_id ?? null,
        row?.turn?.run_id ?? null,
        row?.turn?.state ?? null,
        row?.turn?.is_fresh ?? null,
      ];
    }),
  );
  // Sends the server has no record of, and when that was read.
  const exactMissingAt = new Map<string, number>();
  exactInputQueries.forEach((query, index) => {
    const clientRequestId = pendingManagedLocalInputs[index]?.clientRequestId;
    if (clientRequestId && query.isSuccess && query.data == null) {
      exactMissingAt.set(clientRequestId, query.dataUpdatedAt);
    }
  });
  const exactMissingAtKey = JSON.stringify([...exactMissingAt]);
  // A send's own receipt, read by request id before the projection has it.
  const exactInputRows = useMemo(() => {
    const rows = new Map<string, QueuedInputSummary>();
    exactInputQueries.forEach((query, index) => {
      const row = query.data;
      const clientRequestId = pendingManagedLocalInputs[index]?.clientRequestId;
      if (row && clientRequestId) rows.set(clientRequestId, row);
    });
    return rows;
    // exactInputRowsKey stands for the exact queries' rows.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [exactInputRowsKey, pendingManagedLocalInputs]);
  // The server's input row wins over this page's own read once it is here.
  const receiptFor = useCallback(
    (clientRequestId: string) => served.get(clientRequestId) ?? exactInputRows.get(clientRequestId),
    [exactInputRows, served],
  );

  useEffect(() => {
    const linkedIds = pendingManagedLocalInputs
      .filter((pending) => ACCEPTED_INPUT_PHASES.has(pending.phase))
      .filter((pending) => {
        const servedReceipt = served.get(pending.clientRequestId);
        // The loaded transcript shows it (a send linked to a row this page
        // has not read yet stays until the read brings it in, so it never
        // blanks), or its delivery settled and the server's input row
        // carries it: either way the server's record owns the row from here,
        // for this browser and every other client alike.
        const receipt = receiptFor(pending.clientRequestId);
        return (
          transcriptShowsSend({ ...receipt, client_request_id: pending.clientRequestId }, loaded) ||
          (pending.phase === "delivered" &&
            servedReceipt != null &&
            isHeldByProvider(receiptDelivery(servedReceipt)) &&
            !activeConsoleTurnPhase(servedReceipt.turn?.state))
        );
      })
      .map((pending) => pending.clientRequestId);
    if (linkedIds.length === 0) return;
    for (const clientRequestId of linkedIds) {
      clearInputOutbox(sessionId, clientRequestId);
    }
    setPendingManagedLocalInputs((current) =>
      current.filter((pending) => !linkedIds.includes(pending.clientRequestId)),
    );
  }, [loaded, pendingManagedLocalInputs, receiptFor, served, sessionId, setPendingManagedLocalInputs]);

  useEffect(() => {
    if (pendingManagedLocalInputs.length === 0) return;
    const missingByRequestId = new Map<string, number>(
      JSON.parse(exactMissingAtKey) as [string, number][],
    );
    const nextInputs = pendingManagedLocalInputs.map<PendingManagedLocalInput>(
      (pending) => {
        const receipt = receiptFor(pending.clientRequestId);
        if (!receipt) {
          // This page stopped trying and a read made after that finds no
          // record: Longhouse never got it, so a same-ID Retry is safe.
          const missingAt = missingByRequestId.get(pending.clientRequestId);
          const unanswered =
            pending.phase === "unknown" &&
            pending.attemptEndedAt != null &&
            missingAt != null &&
            missingAt > pending.attemptEndedAt &&
            !postsInFlightRef.current.has(pending.clientRequestId) &&
            !autoRetryTimersRef.current.has(pending.clientRequestId);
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

        const verdict = pendingFromReceipt(receipt);
        const ids = {
          serverLiveInputId: receipt.live_input_id ?? pending.serverLiveInputId,
        };
        if (verdict.phase === "delivered") {
          retainDeliveredInputOutbox(sessionId, pending.clientRequestId);
          return {
            ...pending,
            ...ids,
            phase: "delivered",
            attachments: [],
            attachmentSummaries:
              pending.attachmentSummaries ??
              summarizeInputAttachments(pending.attachments),
            deliveryStatus: verdict.deliveryStatus,
          };
        }
        if (verdict.phase) return { ...pending, ...ids, ...verdict, phase: verdict.phase };
        // "Sending…" only while this page has a request out for it (or a
        // same-ID re-send or update wait scheduled). Otherwise a receipt that
        // is still delivering is Not confirmed: a request that died after
        // writing it leaves it delivering until the server's sweeper fails it.
        const stillSending =
          postsInFlightRef.current.has(pending.clientRequestId) ||
          autoRetryTimersRef.current.has(pending.clientRequestId) ||
          pending.phase === "waiting_for_host";
        return { ...pending, ...ids, phase: stillSending ? pending.phase : "unknown" };
      },
    );
    if (
      nextInputs.some(
        (pending, index) =>
          pending.phase !== pendingManagedLocalInputs[index]?.phase ||
          pending.serverLiveInputId !==
            pendingManagedLocalInputs[index]?.serverLiveInputId ||
          pending.detail !== pendingManagedLocalInputs[index]?.detail ||
          pending.deliveryStatus !==
            pendingManagedLocalInputs[index]?.deliveryStatus,
      )
    ) {
      // A newer render will reconcile its own receipts. Never overwrite a later send.
      setPendingManagedLocalInputs((current) =>
        current === pendingManagedLocalInputs ? nextInputs : current,
      );
    }
  }, [
    autoRetryTimersRef,
    exactMissingAtKey,
    pendingManagedLocalInputs,
    postsInFlightRef,
    receiptFor,
    sessionId,
    setPendingManagedLocalInputs,
  ]);

  const pendingInputIds = new Set(
    pendingManagedLocalInputs.map((pending) => pending.clientRequestId),
  );
  const dismissedInputIds = readDismissedInputIds(sessionId);
  const followUpsFull =
    inputRows.filter(
      ({ input: row }) =>
        row.status === "queued" &&
        row.origin !== "wake" &&
        !(row.client_request_id && pendingInputIds.has(row.client_request_id)) &&
        !(row.client_request_id && dismissedInputIds.has(row.client_request_id)) &&
        !isEndedTurnSteer(row) &&
        !inTranscript(row),
    ).length >= 5;

  // This page's own reads, for sends the projection does not carry yet.
  const exactReceipts = useMemo(() => {
    const rows = new Map(exactInputRows);
    for (const clientRequestId of served.keys()) rows.delete(clientRequestId);
    return rows;
  }, [exactInputRows, served]);

  return {
    echoed,
    isSendLocked,
    followUpsFull,
    exactReceipts,
  };
}
