import { useReadJourney } from "../../shared/api/clientJourney";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { listedTranscriptRevision, sessionFollower } from "./rail/sessionFollower";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  applyPushedInputRows,
  applyPushedProjectionDelta,
  applyWakeRows,
  heldInputsBehind,
  heldInputsMayMove,
  inputsAboveTailMayMove,
  heldInputsMatch,
  inputsAboveTailUnread,
  markInputsAboveTailStale,
  watchOlderPagesRestored,
  watchScrollBack,
  heldTranscriptRevision,
  pushedProjectionDeltaMayApply,
  refreshAgentSessionProjectionTail,
  useAgentSessionProjectionInfinite,
  useAgentSessionWorkspace,
} from "@/shared/api/useAgentSessions";
import { splitInputRows } from "@/shared/session/model/inputRows";
import { useDocumentVisible } from "@/shared/hooks/useDocumentVisible";
import { useWindowActivity } from "@/shared/hooks/useWindowActivity";
import { useOnlineEpoch } from "./useOnlineEpoch";
import {
  emitRenderBeacon,
  emitStateRenderBeacon,
  recordServerClockSkew,
} from "./renderBeacon";
import {
  noteTranscriptCommit,
  noteTranscriptDelta,
  noteTranscriptFallback,
  noteTranscriptWake,
  WAITING_REASON,
} from "./transcriptLatencyBeacon";
import { isSessionClosed } from "@/shared/session/sessionRuntime";
import { activityClaimIsStale } from "@/shared/session/activityEvidence";
import {
  SessionActivityFeed,
  classifyWorkspaceChange,
} from "./sessionActivityFeed";
import {
  buildTimelineModel,
  getPreferredSelectionKey,
  holdLive,
  LIVE_ROW_PROVIDERS,
  unsavedLive,
  withLive,
  shouldRenderTranscriptPreview,
  timelineItemContainsSelection,
  transcriptPreviewKind,
} from "@/shared/session/model";
import {
  connectSessionWorkspaceStream,
  type AgentEventId,
  type AgentSession,
  type AgentSessionProjectionItem,
  type AgentSessionWorkspaceResponse,
  type SessionTranscriptPreview,
  type SessionWakeRows,
  type SessionWorkspaceStreamChange,
  fetchSessionSubagents,
} from "@/shared/api/agents";

const STREAM_FRAME_FRESHNESS_MS = 45_000;
// How long an ingest wake marked "follows" waits for its pushed rows before
// reading them over HTTP. The server reads them in the background, usually in
// well under a second; past this the push is late or lost.
const PUSHED_DELTA_WAIT_MS = 2_000;
// How long rows that follow a revision this page does not hold yet wait for
// the wake (or read) that brings it before the page reads. Two commits of one
// session can publish out of order by a few milliseconds.
const WAKE_ROWS_GAP_WAIT_MS = 300;
// Rows waiting for an earlier revision, at most (a burst of out-of-order wakes).
const WAKE_ROWS_MAX_WAITING = 8;
// Header refreshes start at most this often. A wake can arrive several times a
// second during a turn; once each header read took ~0.2 s the lane ran back to
// back (~2 reads a second per tab). The header is a status bar: a second of
// lag is invisible, and the transcript has its own revision-driven lane.
export const BASE_REFRESH_MIN_INTERVAL_MS = 1_000;
const INITIAL_EVENTS_PAGE_SIZE = 200;
const AUTO_SCROLL_MAX_ATTEMPTS = 12;
/** Fallback polling interval when SSE stream is disconnected.
 *  Short so a broken stream still delivers updates within SLA ceiling. */
const WORKSPACE_FALLBACK_REFRESH_MS =
  (typeof window !== "undefined" && window.__TEST_WORKSPACE_FALLBACK_MS__) ||
  5_000;
/** Console control-liveness poll cadence when the window is unfocused (ambient). */
const CONSOLE_AMBIENT_REFRESH_MS = 30_000;

/** Backoff for a transcript round that failed while the page is behind:
 *  1 s, 2 s, 4 s ... capped, until a round lands or a newer report starts one. */
const TRANSCRIPT_RETRY_BASE_MS = 1_000;
const TRANSCRIPT_RETRY_MAX_MS = 15_000;

/**
 * A running tool call's state follows the session, not a transcript write:
 * the server reads it as "dropped" once the session closes and "completed"
 * once a Cursor run ends (storage_v2_workspace._event_projection). The page
 * applies the same rule to the rows it holds, so closing a session settles
 * its spinners with no read.
 */
export function settleRunningTools(
  items: AgentSessionProjectionItem[],
  session: Pick<AgentSession, "provider" | "runtime_display" | "session_state"> | null,
): AgentSessionProjectionItem[] {
  if (!session) return items;
  const closed =
    session.session_state?.disposition?.state != null
      ? session.session_state.disposition.state === "closed"
      : session.runtime_display?.lifecycle === "closed";
  const cursorRunEnded =
    session.provider === "cursor" && session.session_state?.run?.lifecycle === "ended";
  if (!closed && !cursorRunEnded) return items;
  const settled: "completed" | "dropped" = cursorRunEnded ? "completed" : "dropped";
  let changed = false;
  const next = items.map((item) => {
    if (item.event?.tool_call_state !== "running") return item;
    changed = true;
    return { ...item, event: { ...item.event, tool_call_state: settled } };
  });
  return changed ? next : items;
}

interface UseSessionWorkspaceOptions {
  highlightEventId?: AgentEventId | null;
}

interface PendingRenderBeacon {
  sessionId: string;
  latestEventId: AgentEventId;
  latestEventEmittedAtMs: number | null;
  serverFanoutAtMs: number | null;
  clientReceivedAtMs: number | null;
  pubsubSeq: number | null;
}

interface PendingStateRenderBeacon {
  sessionId: string;
  catalogCommitSeq: number;
  serverFanoutAtMs: number | null;
  clientReceivedAtMs: number | null;
  pubsubSeq: number | null;
}

function getProjectionItemKey(item: AgentSessionProjectionItem): string {
  if (item.kind === "event" && item.event) {
    return `event:${item.event.id}`;
  }
  if (item.kind === "action" && item.action) {
    return `action:${item.action.id}`;
  }
  return `seam:${item.session_id}:${item.timestamp}`;
}

/**
 * One row per key, where it first appears, carrying its newest copy: pages are
 * oldest first and the tail is read most recently, so a later copy of a row
 * (a tool call that finished) wins over an older page's. Input rows are left
 * where each copy stands: the server moves an input (to where its turn
 * started), so the newest copy's place wins (settleInputItems).
 */
function mergeProjectionItems(items: AgentSessionProjectionItem[]): AgentSessionProjectionItem[] {
  const newest = new Map<string, AgentSessionProjectionItem>();
  let rows = 0;
  for (const item of items) {
    if (item.kind === "input") continue;
    rows += 1;
    newest.set(getProjectionItemKey(item), item);
  }
  if (newest.size === rows) return items;
  const merged: AgentSessionProjectionItem[] = [];
  for (const item of items) {
    if (item.kind === "input") {
      merged.push(item);
      continue;
    }
    const key = getProjectionItemKey(item);
    const latest = newest.get(key);
    if (!latest) continue;
    merged.push(latest);
    newest.delete(key);
  }
  return merged;
}

function shouldRefreshWorkspaceSession(
  session: AgentSession | null | undefined,
): boolean {
  if (!session) {
    return false;
  }

  // Closed and failed-launch sessions cannot keep polling because of a stale
  // pending interaction or activity signal.
  const launchState = session.session_state.launch?.state;
  return (
    !isSessionClosed(session) &&
    launchState !== "failed" &&
    launchState !== "abandoned"
  );
}

function applyTranscriptPreviewToSession(
  session: AgentSession,
  transcriptPreview: SessionTranscriptPreview | null,
): AgentSession {
  return {
    ...session,
    transcript_preview: transcriptPreview,
  };
}

export function useSessionWorkspace(
  sessionId: string | null,
  options: UseSessionWorkspaceOptions = {},
) {
  const highlightEventId = options.highlightEventId ?? null;
  const documentVisible = useDocumentVisible();
  const windowActivity = useWindowActivity();
  const windowActivityRef = useRef(windowActivity);
  windowActivityRef.current = windowActivity;
  const onlineEpoch = useOnlineEpoch();
  const queryClient = useQueryClient();
  const [streamConnected, setStreamConnected] = useState(false);
  // When the stream last reported thinking (for streamAhead in the NOW bar
  // before session_state flips to live). The thought prose itself lives in
  // `live.held` and renders inside the transcript's WorkWindow for every provider.
  const [streamThinkingAt, setStreamThinkingAt] = useState<string | null>(null);
  const [streamTranscriptPreview, setStreamTranscriptPreview] = useState<
    SessionTranscriptPreview | null | undefined
  >(undefined);
  // Every live item this page saw and the transcript does not show yet:
  // replies and thoughts for all providers, plus calls for LIVE_ROW_PROVIDERS.
  // Fed frame by frame, so two frames in one render both count; frames
  // that come before the session has loaded are held too.
  const [live, setLive] = useState<{ sessionId: string | null; held: readonly SessionTranscriptPreview[] }>({
    sessionId: null,
    held: [],
  });
  const holdRowsRef = useRef(true);
  const observeLive = useCallback(
    (preview: SessionTranscriptPreview | null | undefined) => {
      setLive((current) => {
        const held = current.sessionId === sessionId ? current.held : [];
        const next = holdLive(held, preview, { rows: holdRowsRef.current, thoughts: true });
        return next === current.held && current.sessionId === sessionId ? current : { sessionId, held: next };
      });
    },
    [sessionId],
  );
  const streamEpochRef = useRef<string | null>(null);
  const pendingRenderBeaconRef = useRef<PendingRenderBeacon | null>(null);
  const pendingStateRenderBeaconRef = useRef<PendingStateRenderBeacon | null>(
    null,
  );
  const [pendingRenderBeaconVersion, setPendingRenderBeaconVersion] =
    useState(0);
  const [pendingStateRenderBeaconVersion, setPendingStateRenderBeaconVersion] =
    useState(0);
  // One frame per stream wake, kept out of React state on purpose: the
  // activity strip subscribes directly and repaints its own canvas.
  const activityFeedRef = useRef<SessionActivityFeed | null>(null);
  if (activityFeedRef.current === null) {
    activityFeedRef.current = new SessionActivityFeed();
  }
  const activityFeed = activityFeedRef.current;

  useEffect(() => {
    setStreamTranscriptPreview(undefined);
    setStreamThinkingAt(null);
    pendingRenderBeaconRef.current = null;
    pendingStateRenderBeaconRef.current = null;
    activityFeed.reset();
  }, [sessionId, activityFeed]);

  const [showAbandonedBranches, setShowAbandonedBranches] = useState(false);
  const branchMode = showAbandonedBranches ? "all" : "head";
  const {
    data: workspaceData,
    isFetching: fetchingWorkspace,
    isLoading: sessionLoading,
    error: sessionError,
  } = useAgentSessionWorkspace(sessionId, {
    limit: INITIAL_EVENTS_PAGE_SIZE,
    branch_mode: branchMode,
    headerRefresh: true,
    refetchInterval: (query) => {
      if (!documentVisible) {
        return false;
      }
      const currentSession = query.state.data?.session;
      // Keep re-asking after a failed refresh so a brief outage heals itself.
      if (query.state.error) {
        return WORKSPACE_FALLBACK_REFRESH_MS;
      }
      if (!currentSession) {
        return false;
      }
      if (!shouldRefreshWorkspaceSession(currentSession)) {
        return false;
      }

      // An activity window is retired by the reader's clock, not by a server
      // frame, so a quiet stream can still be rendering work the server has
      // already stopped asserting. Re-ask so the server answers with its own
      // last-seen label instead of leaving the client's stale claim on screen.
      // `activityClaimIsStale` goes false once that answer lands, so a wedged
      // session costs one refresh per cadence, not a permanent poll.
      if (
        activityClaimIsStale(
          currentSession.session_state.activity,
          Date.now(),
        )
      ) {
        return WORKSPACE_FALLBACK_REFRESH_MS;
      }

      if (streamConnected) {
        // Machine-control connect/disconnect is process-local state, not a
        // durable workspace mutation, so it does not wake the session SSE
        // stream. Keep a focused Console workspace polling until that state
        // has its own fanout contract; back off when the window is ambient.
        if (
          currentSession.session_state.mode === "console" ||
          (currentSession.session_state.mode === "helm" &&
            currentSession.session_state.run?.lifecycle === "ended")
        ) {
          return windowActivityRef.current === "ambient"
            ? CONSOLE_AMBIENT_REFRESH_MS
            : WORKSPACE_FALLBACK_REFRESH_MS;
        }
        return false;
      }

      // Stream is down: poll at the shorter fallback cadence.
      return WORKSPACE_FALLBACK_REFRESH_MS;
    },
  });
  useReadJourney("read", sessionId, fetchingWorkspace,
    workspaceData?.session?.id === sessionId && Array.isArray(workspaceData?.projection?.items), sessionError);
  const knownWorkspaceFingerprint =
    workspaceData?.workspace_revision?.fingerprint ?? null;
  const knownWorkspaceFingerprintRef = useRef(knownWorkspaceFingerprint);
  knownWorkspaceFingerprintRef.current = knownWorkspaceFingerprint;
  const workspaceReady = workspaceData !== undefined;

  // Transcript sync: the page holds the transcript at a revision, and every
  // source that reports the server's revision (the stream's frames, a
  // workspace snapshot) goes through one comparison. The transcript is read
  // when, and only when, the server's revision is newer than the one held.
  // Why: on 2026-11-15 a detail page froze mid-session because it decided
  // whether to re-read by classifying stream frames. A reattach's first
  // `workspace_changed` (latest_event_id 0, no change_kind) looked like "not a
  // transcript change", and one hung read blocked every later wake. Nothing
  // but "server revision > held revision" may decide; the lane runs one round
  // with at most one queued, and a round that ends still behind retries with
  // backoff (a turn's last reply can be the last report for a long while).
  // A read never replaces a tail with a lower revision in the same generation,
  // and a delta at or below the held revision is a no-op that counts as
  // applied (treating it as a miss would turn every duplicate into a full read).
  const observeTranscriptRevisionRef = useRef<
    ((revision: number | null | undefined, options?: { follows?: boolean }) => void) | null
  >(null);

  // SSE stream subscription — refreshes queries on server-side change detection
  useEffect(() => {
    // Always reset connection state at effect entry; the replacement stream
    // hasn't confirmed yet, so the fallback poll should stay armed until the
    // fresh onConnected fires.
    setStreamConnected(false);

    if (!sessionId || !documentVisible) {
      return;
    }

    // Only the header: once the transcript pages are held this is a
    // header-only read (useAgentSessionWorkspace headerRefresh). The rail's
    // session list keeps its own refresh (30 s poll); reading it on every wake
    // was an 800 ms catalog scan per update. Before this, every stream wake
    // re-read a 200-row transcript page (~230 KB) the page then discarded: an
    // open tab on an active turn made 25 full reads at 2.2 s median in a minute,
    // against 126 header reads at 0.23 s now. The stream stays a carrier of
    // coordinates; pushing state or header fields over it was rejected.
    const baseRefreshQueryKeys = [["agent-session-workspace", sessionId]] as const;
    // Read beside the transcript whenever it is read. The paged transcript
    // itself is refreshed by refreshAgentSessionProjectionTail, never
    // invalidated: an invalidation would drop the pages above the tail.
    const transcriptRefreshQueryKeys = [["session-subagents", sessionId]] as const;
    // Two independent coalescing lanes. Every wake refreshes the workspace
    // snapshot; the transcript lane runs only when the server reports a newer
    // transcript. Each lane runs one round at a time and queues at most one
    // more, so a burst of wakes costs two reads, and neither lane waits for the
    // other (stranger run F6).
    const base: { inFlight: boolean; queued: boolean; lastStartedAt: number; timer: number | null } = {
      inFlight: false,
      queued: false,
      lastStartedAt: Number.NEGATIVE_INFINITY,
      timer: null,
    };
    // Workers this session spawned, read when one of them commits. Its own
    // lane, coalesced like the base one: a fan-out of busy workers wakes this
    // page once per worker write.
    const workers: { inFlight: boolean; queued: boolean; lastStartedAt: number; timer: number | null } = {
      inFlight: false,
      queued: false,
      lastStartedAt: Number.NEGATIVE_INFINITY,
      timer: null,
    };
    const transcript = {
      inFlight: false,
      queued: false,
      // The newest revision a round now running (or queued) is sure to cover:
      // it started after that revision was reported, and reads only rise.
      covers: 0,
      retirePreview: false,
      // Consecutive failed rounds, for the retry backoff.
      failures: 0,
      // The last round's read landed yet the page is still behind what was
      // reported before it started: the next round reads the whole tail
      // instead of the same delta again.
      readWhole: false,
      // Input rows were asked for while this round ran: it may have read
      // before the change that asked, so landing does not settle them.
      inputsAskedLate: false,
      // The next round reads the whole tail for input rows: they changed
      // while no stream was attached, and an input the page never held may
      // stand anywhere in it, before a delta's rows. Kept until one lands.
      inputsWhole: false,
    };
    let disposed = false;
    let latestReported = 0;
    let retryTimer: number | null = null;
    // The page owes a read for input rows: a frame or a declined push sent it
    // to read, and no round has landed since. Input rows change at the held
    // revision, so "behind" never says so. An "unchanged" frame does not
    // excuse the read (it means unchanged since the last push, which this page
    // declined or never held): the round or its backoff retry still reads.
    let inputsOwed = false;
    // `covered`: a round this frame started reads them already. `whole`: the
    // round reads the whole tail (set before a frame's own round starts, so
    // that one does).
    const oweInputs = ({ covered = false, whole = false }: { covered?: boolean; whole?: boolean } = {}) => {
      inputsOwed = true;
      if (whole && !covered) transcript.inputsWhole = true;
      // Inputs above the tail read before now are read again.
      markInputsAboveTailStale(queryClient, sessionId);
      if (covered) return;
      if (transcript.inFlight) transcript.inputsAskedLate = true;
      runTranscript();
    };
    /**
     * A receipt, turn or runtime change moves an input row without a new
     * revision. A push carries the tail only, so an input held above it that
     * may move is read over HTTP, pushed rows or not; an "unchanged" frame
     * (the receipts match the last push) reads nothing. Otherwise the server pushes the tail for the change, or says no
     * input row changed since its last push ("unchanged", which counts only
     * once the page holds that push). Otherwise
     * the page reads when the server did neither (the push ran out its time,
     * or an input that can still change sits above the pushed rows): for a
     * flagged burst, whose receipts the server checked, and for a receipt or
     * turn change, which may be another client's new send; for a runtime
     * change from an older server, only while a held input can still change.
     * An ingest alone changes no input. `readingBefore`: a round was running
     * before this frame.
     */
    const takeInputChange = (data: SessionWorkspaceStreamChange, readingBefore: boolean) => {
      // The server flags every burst that held such a change (a turn ending
      // beside an ingest is named "ingest"); an older server says so only by
      // the frame's kind.
      const flagged = data.inputs_moved === true;
      if (!flagged && data.change_kind !== "console_turn" && data.change_kind !== "runtime") return;
      if (typeof data.transcript_revision !== "number") return;
      // "unchanged": no receipt changed since the last push, so nothing read
      // since needs reading again, above the tail or in it. Work already owed
      // (a read that failed or ran out, a pass not finished) has its round or
      // backoff driving it; restarting it here would re-read the older pages
      // on every runtime frame for as long as a steer from early in a long
      // turn stays unlinked. What a frame cannot tell (a page put back from
      // disk, a re-read a remount cut off) is read when the page is restored
      // or the stream attaches.
      if (data.input_rows === "unchanged") return;
      if (inputsAboveTailMayMove(queryClient, sessionId)) {
        oweInputs({ covered: !readingBefore && transcript.inFlight });
        return;
      }
      if (data.projection_delta === "follows" || behind(data.transcript_revision)) return;
      if (flagged || data.change_kind === "console_turn" || heldInputsMayMove(queryClient, sessionId)) oweInputs();
    };

    // The live item this stream last showed (reply text, a call or a subagent).
    let heldPreview: SessionTranscriptPreview | null = null;
    const applyStreamTranscriptPreview = (
      transcriptPreview: SessionTranscriptPreview | null,
      { keepThinking = false }: { keepThinking?: boolean } = {},
    ) => {
      heldPreview = transcriptPreview;
      setStreamTranscriptPreview(transcriptPreview);
      observeLive(transcriptPreview);
      // Reply text or an empty preview clears the stream-ahead thinking timestamp.
      const endsThought = !transcriptPreview || transcriptPreviewKind(transcriptPreview) === "reply";
      if (!keepThinking && endsThought) setStreamThinkingAt(null);
      queryClient.setQueriesData<AgentSessionWorkspaceResponse>(
        { queryKey: ["agent-session-workspace", sessionId] },
        (current) => {
          if (!current) return current;
          return {
            ...current,
            session: applyTranscriptPreviewToSession(
              current.session,
              transcriptPreview,
            ),
            thread: {
              ...current.thread,
              sessions: current.thread.sessions.map((item) =>
                item.id === sessionId
                  ? applyTranscriptPreviewToSession(item, transcriptPreview)
                  : item,
              ),
            },
          };
        },
      );
    };
    const retireReplyPreview = () => {
      transcript.retirePreview = false;
      // An ingest that reports no preview retires live reply text, whose
      // durable copy is now on the page. A call or subagent stays: an ingest
      // says nothing about it (OMP writes a hidden line as each tool starts),
      // and its own end frame, reply text or the turn's end retires it.
      if (heldPreview && transcriptPreviewKind(heldPreview) !== "reply") return;
      // Nor does it take a live thought: the prompt's own ingest lands while thinking.
      applyStreamTranscriptPreview(null, { keepThinking: true });
    };
    let freshnessTimer: number | null = null;
    let stateDeltaWaitTimer: number | null = null;
    const armFreshnessDeadline = () => {
      setStreamConnected(true);
      if (freshnessTimer !== null) window.clearTimeout(freshnessTimer);
      freshnessTimer = window.setTimeout(() => {
        freshnessTimer = null;
        if (!disposed) setStreamConnected(false);
      }, STREAM_FRAME_FRESHNESS_MS);
    };

    const runBase = () => {
      if (base.inFlight || base.timer !== null) {
        base.queued = base.queued || base.inFlight;
        return;
      }
      // Wakes inside the interval collapse into one refresh at its end.
      const wait = base.lastStartedAt + BASE_REFRESH_MIN_INTERVAL_MS - Date.now();
      if (wait > 0) {
        base.timer = window.setTimeout(() => {
          base.timer = null;
          if (!disposed) runBase();
        }, wait);
        return;
      }
      base.inFlight = true;
      base.lastStartedAt = Date.now();
      void Promise.all(
        baseRefreshQueryKeys.map((queryKey) =>
          queryClient.invalidateQueries({ queryKey }, { cancelRefetch: false }),
        ),
      ).finally(() => {
        base.inFlight = false;
        if (disposed || !base.queued) return;
        base.queued = false;
        runBase();
      });
    };

    const runWorkers = () => {
      if (workers.inFlight || workers.timer !== null) {
        workers.queued = workers.queued || workers.inFlight;
        return;
      }
      const wait = workers.lastStartedAt + BASE_REFRESH_MIN_INTERVAL_MS - Date.now();
      if (wait > 0) {
        workers.timer = window.setTimeout(() => {
          workers.timer = null;
          if (!disposed) runWorkers();
        }, wait);
        return;
      }
      workers.inFlight = true;
      workers.lastStartedAt = Date.now();
      void Promise.all(
        transcriptRefreshQueryKeys.map((queryKey) =>
          queryClient.invalidateQueries({ queryKey }, { cancelRefetch: false }),
        ),
      ).finally(() => {
        workers.inFlight = false;
        if (disposed || !workers.queued) return;
        workers.queued = false;
        runWorkers();
      });
    };

    // A frame marked "follows" is trailed by a projection_delta frame with the
    // newest rows. The transcript waits for a pushed delta that reaches the
    // reported revision, then reads over HTTP if none came in time. The wait
    // runs from the first frame it covers, so a steady run of frames cannot
    // postpone the read forever.
    let deltaWait: number | null = null;
    let awaitedRevision = 0;
    const stopWaitingForDelta = () => {
      awaitedRevision = 0;
      if (deltaWait === null) return;
      window.clearTimeout(deltaWait);
      deltaWait = null;
    };
    const behind = (revision: number) => {
      const held = heldTranscriptRevision(queryClient, sessionId);
      return held === null || revision > held;
    };

    // Rows a wake carried that follow a revision not held yet, by that revision.
    const waitingRows = new Map<number, SessionWakeRows>();
    let gapWait: number | null = null;
    const stopGapWait = () => {
      if (gapWait === null) return;
      window.clearTimeout(gapWait);
      gapWait = null;
    };
    /**
     * Applies waiting rows that now continue the held transcript, in order.
     * Rows the page already covers are dropped. True when rows that reached
     * their turn could not continue the held rows after all (a provisional
     * call or a turn end landed with the revision they follow): only a read
     * brings them now, and the caller starts one.
     */
    const drainWaitingRows = (): boolean => {
      let refused = false;
      for (;;) {
        const held = heldTranscriptRevision(queryClient, sessionId);
        if (held === null) break;
        for (const base of [...waitingRows.keys()]) {
          const rows = waitingRows.get(base);
          if (rows && rows.transcript_revision <= held) {
            // A read brought these rows before the revision they follow arrived.
            waitingRows.delete(base);
            noteTranscriptFallback(sessionId, rows.transcript_revision, "client:read_first");
          }
        }
        const next = waitingRows.get(held);
        if (!next) break;
        waitingRows.delete(held);
        const outcome = applyWakeRows(queryClient, sessionId, next);
        if (!outcome.applied) {
          // Rows after these follow a revision only that read brings.
          refused = true;
          noteTranscriptFallback(sessionId, latestReported, `client:${outcome.reason}`);
          waitingRows.clear();
          break;
        }
        noteTranscriptDelta(sessionId, next.transcript_revision, "wake");
      }
      if (waitingRows.size === 0) stopGapWait();
      return refused;
    };
    /**
     * Rows wait at most WAKE_ROWS_GAP_WAIT_MS for the revision they follow;
     * then the page reads. Never armed while a read runs: its end drains the
     * rows and arms this if they still wait. Nor does it read while a pushed
     * delta is awaited: that delta, or the read when it does not come, brings
     * the revision, and both drain the rows.
     */
    const armGapWait = () => {
      if (gapWait !== null || waitingRows.size === 0) return;
      gapWait = window.setTimeout(() => {
        gapWait = null;
        if (disposed) return;
        if (drainWaitingRows()) {
          runTranscript();
          return;
        }
        // A read started meanwhile (a rewrite, a wake without rows) brings it.
        if (transcript.inFlight || deltaWait !== null) return;
        if (behind(latestReported)) {
          waitingRows.clear();
          noteTranscriptFallback(sessionId, latestReported, "client:gap");
          runTranscript();
        }
      }, WAKE_ROWS_GAP_WAIT_MS);
    };
    /**
     * The rows an ingest wake carried. True when the page holds them now (or
     * holds them on the way: they wait briefly for the revision they follow);
     * false when they can't continue what is held, and the page reads.
     */
    const takeWakeRows = (rows: SessionWakeRows): boolean => {
      const outcome = applyWakeRows(queryClient, sessionId, rows);
      if (outcome.applied) {
        latestReported = Math.max(latestReported, rows.transcript_revision);
        noteTranscriptDelta(sessionId, rows.transcript_revision, "wake");
        if (drainWaitingRows()) runTranscript();
        for (const queryKey of transcriptRefreshQueryKeys) {
          void queryClient.invalidateQueries({ queryKey }, { cancelRefetch: false });
        }
        if (transcript.retirePreview && !transcript.inFlight) retireReplyPreview();
        // The once-a-minute full read that corrects drift no longer holds
        // these rows back: it runs after them.
        if (outcome.fullReadDue && !transcript.inFlight) runTranscript();
        return true;
      }
      if (outcome.reason === "behind" && waitingRows.size < WAKE_ROWS_MAX_WAITING) {
        waitingRows.set(rows.base_revision, rows);
        latestReported = Math.max(latestReported, rows.transcript_revision);
        noteTranscriptFallback(sessionId, rows.transcript_revision, WAITING_REASON);
        // A read already running brings the revision these follow, and its
        // end arms the wait if it did not; otherwise the wake that does is a
        // moment away, or lost.
        if (!transcript.inFlight) armGapWait();
        return true;
      }
      noteTranscriptFallback(sessionId, rows.transcript_revision, `client:${outcome.reason}`);
      return false;
    };

    const runTranscript = () => {
      if (transcript.inFlight) {
        transcript.queued = true;
        return;
      }
      stopWaitingForDelta();
      transcript.inFlight = true;
      transcript.covers = latestReported;
      transcript.inputsAskedLate = false;
      const inputsWhole = transcript.inputsWhole;
      const whole = transcript.readWhole || inputsWhole;
      transcript.readWhole = false;
      transcript.inputsWhole = false;
      // The subagent list is read beside the transcript, not as part of the
      // round: the round holds pushed rows that wait on it, and that read has
      // no deadline of its own.
      for (const queryKey of transcriptRefreshQueryKeys) {
        void queryClient.invalidateQueries({ queryKey }, { cancelRefetch: false });
      }
      void refreshAgentSessionProjectionTail(queryClient, sessionId, { whole })
        .catch(() => false)
        .then((tailRead) => {
          transcript.inFlight = false;
          if (disposed) return;
          if (!tailRead && inputsWhole) transcript.inputsWhole = true;
          // Rows that arrived during the read continue what it brought; rows
          // it left unable to continue are read next, at once.
          if (drainWaitingRows()) transcript.queued = true;
          // The read landed and the page is still behind a revision reported
          // before it started: whatever kept it (held rows the server no
          // longer serves, a join it could not make), the same delta would
          // keep it again.
          transcript.readWhole = tailRead && transcript.covers > 0 && behind(transcript.covers);
          // Named on the beacon, so a stall of this kind shows in transcript-latency.
          if (transcript.readWhole) noteTranscriptFallback(sessionId, latestReported, "client:read_behind");
          // A landed round settles the input rows it was asked for, unless
          // the inputs it brought are older than ones held before it (a newer
          // revision read at an older receipts commit, which the round
          // already read once more): those are read again with the backoff.
          const tailOwed = heldInputsBehind(queryClient, sessionId);
          const olderInputs = tailRead && tailOwed;
          if (tailRead) inputsOwed = transcript.inputsAskedLate || olderInputs;
          if (olderInputs) transcript.failures += 1;
          // A round that did not land owes, whatever started it, a tail that
          // still owes its inputs a read (the round's own read once more
          // failed: an input a re-read above the tail saw move is held
          // nowhere until it lands), and the inputs above the tail it left
          // unread (a read failed, or the round ran out of reads). The read
          // that brings the owed inputs_seq, or closes their pass, lands.
          if (!tailRead && (tailOwed || inputsAboveTailUnread(queryClient, sessionId))) inputsOwed = true;
          if (transcript.queued) {
            transcript.queued = false;
            if (behind(latestReported) || inputsOwed) {
              runTranscript();
              return;
            }
          }
          if (transcript.retirePreview) retireReplyPreview();
          // Still behind what the server reported (the read failed, ran out
          // its deadline, or saw an older snapshot), or still owing input
          // rows: try again with backoff. A turn's last reply may be the last
          // report for a long while, so waiting for the next one is not enough.
          if ((!behind(latestReported) || latestReported === 0) && !inputsOwed) {
            transcript.failures = 0;
            return;
          }
          // Rows that came during the read and follow a revision it did not
          // bring wait as rows always do, then read.
          if (waitingRows.size > 0 && !transcript.readWhole) {
            armGapWait();
            return;
          }
          // A read that landed and left the page behind counts as a failure
          // for the backoff, and the retry reads the whole tail. Older inputs
          // were counted above.
          if (!olderInputs) {
            transcript.failures = tailRead && !transcript.readWhole ? 0 : transcript.failures + 1;
          }
          if (retryTimer !== null) return;
          const delay = Math.min(
            TRANSCRIPT_RETRY_BASE_MS * 2 ** Math.max(0, transcript.failures - 1),
            TRANSCRIPT_RETRY_MAX_MS,
          );
          retryTimer = window.setTimeout(() => {
            retryTimer = null;
            if (!disposed && (behind(latestReported) || inputsOwed)) runTranscript();
          }, delay);
        });
    };

    /**
     * The one rule. `revision` is the server's transcript revision from any
     * source; null means a source that should carry one did not (an older
     * server, or a catalog read that failed), which reads to be safe.
     */
    const observeTranscriptRevision = (
      revision: number | null | undefined,
      { follows = false }: { follows?: boolean } = {},
    ) => {
      if (typeof revision === "number") {
        latestReported = Math.max(latestReported, revision);
        if (!behind(revision)) {
          if (transcript.retirePreview && !transcript.inFlight && deltaWait === null) {
            retireReplyPreview();
          }
          return;
        }
        // A round already running started after this revision was reported.
        if (transcript.inFlight && revision <= transcript.covers) return;
      }
      if (
        follows &&
        typeof revision === "number" &&
        !transcript.inFlight &&
        pushedProjectionDeltaMayApply(queryClient, sessionId)
      ) {
        awaitedRevision = Math.max(awaitedRevision, revision);
        if (deltaWait === null) {
          deltaWait = window.setTimeout(() => {
            deltaWait = null;
            const awaited = awaitedRevision;
            awaitedRevision = 0;
            if (disposed) return;
            if (behind(awaited)) {
              runTranscript();
              return;
            }
            // Rows that waited on the delta and still wait get the gap wait.
            armGapWait();
            if (transcript.retirePreview) retireReplyPreview();
          }, PUSHED_DELTA_WAIT_MS);
        }
        return;
      }
      runTranscript();
    };
    observeTranscriptRevisionRef.current = observeTranscriptRevision;

    // The rail can already know this cached transcript is behind. Start the
    // delta alongside stream setup, without waiting for the connected frame.
    // A cold workspace brings its own tail in the initial read.
    if (workspaceReady && heldTranscriptRevision(queryClient, sessionId) !== null) {
      const listed = listedTranscriptRevision(queryClient, sessionId);
      if (listed !== null && behind(listed) && !sessionFollower(queryClient).readingThrough(sessionId, listed)) {
        observeTranscriptRevision(listed);
      }
    }

    // An attach that found nothing held, by the receipts it named: the first
    // read to land is compared with them (a change between the attach and
    // that read reaches no frame).
    let attachSig: { sig: string | undefined } | null = null;
    // Older pages put back from the device's cache hold input rows as old as
    // the disk copy: read any that may have moved.
    const stopWatchingRestores = watchOlderPagesRestored(sessionId, () => {
      if (!disposed && inputsAboveTailUnread(queryClient, sessionId)) oweInputs();
    });
    // An older page read by scrolling back may hold input rows a turn change
    // passed while it was read, and may undo what landed meanwhile: no frame
    // will say so, since the change's frame came first.
    const stopWatchingScrollBack = watchScrollBack(queryClient, sessionId, (undone) => {
      if (!disposed) oweInputs({ whole: undone });
    });
    const stopWatchingFirstRead = queryClient.getQueryCache().subscribe(() => {
      if (attachSig === null || disposed) return;
      const match = heldInputsMatch(queryClient, sessionId, attachSig.sig);
      if (match === null) return;
      attachSig = null;
      if (match) return;
      // Not inside the cache's own notification.
      queueMicrotask(() => {
        if (!disposed) oweInputs({ whole: true });
      });
    });

    const cleanup = connectSessionWorkspaceStream(
      sessionId,
      {
        onConnected: (data) => {
          streamEpochRef.current = data?.stream_epoch ?? null;
          recordServerClockSkew(data?.server_now_ms);
          armFreshnessDeadline();
          // Input rows change at the held revision, so the revision cannot
          // say what changed while no stream was attached (a receipt or turn
          // change, or the pushed rows after a frame a gap cut off; the new
          // connection's pushes start over). The attach names the receipts it
          // starts from: held rows drawn from others are read once, the whole
          // tail, since an input the page never held may stand before a
          // delta's rows. (One anchored above even the whole tail page needs
          // a lost push and more new rows than a page holds while away; the
          // page does not look for it.) With nothing held, the first read is
          // compared once it lands.
          const match = heldInputsMatch(queryClient, sessionId, data?.inputs_sig);
          attachSig = match === null ? { sig: data?.inputs_sig } : null;
          // Input work a page left unfinished (an older page's read that
          // failed, a tail that owes its inputs a read) is in the cache, not
          // in this stream: it outlives a remount, which loses its retry.
          const unfinished =
            match !== null && (inputsAboveTailUnread(queryClient, sessionId) || heldInputsBehind(queryClient, sessionId));
          // Before the revision is observed, so a round that starts reads whole.
          if (match === false) transcript.inputsWhole = true;
          // A fresh attachment (a reconnect, a tab shown again, a new server
          // process) learns where the transcript is here, whatever it missed.
          const readingBefore = transcript.inFlight;
          observeTranscriptRevision(data?.transcript_revision);
          if (match === false || unfinished) {
            oweInputs({ covered: !readingBefore && transcript.inFlight, whole: match === false });
          }
        },
        onHeartbeat: () => {
          activityFeed.markHeartbeat();
          armFreshnessDeadline();
        },
        onReplayGap: () => {
          // Frames were lost: the snapshot is re-read, and the transcript
          // follows the revision the next frame reports. A lost frame may
          // have been a worker's commit, which no later frame repeats.
          runBase();
          runWorkers();
        },
        onWorkspaceChanged: (data) => {
          recordServerClockSkew(data?.server_now_ms);
          noteTranscriptWake(
            sessionId,
            data,
            heldTranscriptRevision(queryClient, sessionId),
          );
          armFreshnessDeadline();
          const frameKind = classifyWorkspaceChange(data);
          if (frameKind) activityFeed.push(frameKind);
          // A wake replayed on reconnect is not a live change: timing its
          // render would time how long the tab was away.
          if (!data.replayed && data.catalog_commit_seq != null && data.catalog_commit_seq > 0) {
            pendingStateRenderBeaconRef.current = {
              sessionId,
              catalogCommitSeq: data.catalog_commit_seq,
              serverFanoutAtMs: data.server_fanout_at_ms ?? null,
              clientReceivedAtMs: Date.now(),
              pubsubSeq: data.pubsub_seq ?? null,
            };
            setPendingStateRenderBeaconVersion((value) => value + 1);
          }
          if (
            data.transcript_preview?.kind === "thinking" &&
            shouldRenderTranscriptPreview(data.transcript_preview)
          ) {
            setStreamThinkingAt(data.transcript_preview.timestamp ?? null);
            observeLive(data.transcript_preview);
            pendingRenderBeaconRef.current = {
              sessionId,
              latestEventId: data.latest_event_id,
              latestEventEmittedAtMs: data.latest_event_emitted_at_ms ?? null,
              serverFanoutAtMs: data.server_fanout_at_ms ?? null,
              clientReceivedAtMs: Date.now(),
              pubsubSeq: data.pubsub_seq ?? null,
            };
            setPendingRenderBeaconVersion((version) => version + 1);
            return;
          }
          // An ingest does not clear the live thinking row: the user's own
          // prompt is ingested a moment after thinking starts, and clearing it
          // there dropped the row (and its `t` key) until the next frame.
          // projectionItemsWithTranscriptPreview retires it once a durable
          // event as new as the thinking lands.
          const hasTranscriptPreview = Object.prototype.hasOwnProperty.call(
            data,
            "transcript_preview",
          );
          const transcriptPreview = data.transcript_preview ?? null;
          const isFreshTranscriptPreview =
            transcriptPreview !== null &&
            shouldRenderTranscriptPreview(transcriptPreview);
          // Frames that speak for the reply preview: an ingest, a preview, and
          // the attach frame. A runtime wake's copy is not authoritative.
          const speaksForPreview =
            !data.change_kind ||
            data.change_kind === "ingest" ||
            data.change_kind === "transcript_preview";
          if (hasTranscriptPreview && (speaksForPreview || isFreshTranscriptPreview)) {
            if (transcriptPreview === null && data.change_kind === "ingest") {
              // The durable rows that replace the preview are not on the page
              // until the transcript round lands; clearing it now blanked the
              // live reply for a whole fetch.
              transcript.retirePreview = true;
            } else {
              transcript.retirePreview = false;
              applyStreamTranscriptPreview(transcriptPreview);
            }
          }

          pendingRenderBeaconRef.current = {
            sessionId,
            latestEventId: data.latest_event_id,
            latestEventEmittedAtMs: data.latest_event_emitted_at_ms ?? null,
            serverFanoutAtMs: data.server_fanout_at_ms ?? null,
            clientReceivedAtMs: Date.now(),
            pubsubSeq: data.pubsub_seq ?? null,
          };
          setPendingRenderBeaconVersion((version) => version + 1);

          // A live preview is provisional text ahead of its durable write: it
          // says nothing about the transcript, so it neither reads it nor
          // re-reads the snapshot.
          if (isFreshTranscriptPreview) return;
          // A worker this session spawned committed. The parent's own
          // transcript is often silent while it waits on its workers, so the
          // transcript lane never reads the subagent list again; read it here.
          if (data.change_kind === "ingest_dependency") runWorkers();
          if (data.state_delta === "follows") {
            // Wait briefly for the pushed `state_delta` frame before falling
            // back to an HTTP `/workspace` refetch.
            if (stateDeltaWaitTimer === null) {
              stateDeltaWaitTimer = window.setTimeout(() => {
                stateDeltaWaitTimer = null;
                if (!disposed) runBase();
              }, PUSHED_DELTA_WAIT_MS);
            }
          } else {
            runBase();
          }
          const readingBefore = transcript.inFlight;
          // An ingest wake may carry the commit's rows: applied here, the
          // revision it reports is held and nothing is read.
          if (
            data.change_kind === "ingest" &&
            data.rows &&
            typeof data.transcript_revision === "number" &&
            takeWakeRows(data.rows)
          ) {
            takeInputChange(data, readingBefore);
            return;
          }
          // The attach frame and every wake after a catalog read carry the
          // revision. An ingest frame without one could not read the catalog,
          // so it reads to be safe; other frames without one are not about
          // the transcript.
          const carriesRevision = Object.prototype.hasOwnProperty.call(
            data,
            "transcript_revision",
          );
          if (carriesRevision || data.change_kind === "ingest") {
            observeTranscriptRevision(data.transcript_revision, {
              follows: data.projection_delta === "follows",
            });
          }
          takeInputChange(data, readingBefore);
        },
        onProjectionDelta: (data) => {
          armFreshnessDeadline();
          // Rows no newer than the held tail: already here, or overtaken.
          // They must not cancel a wait for newer ones. At the held revision
          // the input rows may still be newer (a receipt or turn change).
          const deltaRevision = data.delta.transcript_revision;
          // Whether the push's burst moved inputs decides whether it may pass
          // a held input that may move. Missing counts as moved: the push then
          // declines over such an input and the round reads instead.
          const pushed = { inputsMoved: data.inputs_moved !== false };
          if (typeof deltaRevision === "number" && !behind(deltaRevision)) {
            if (!applyPushedInputRows(queryClient, sessionId, data.delta, pushed)) oweInputs();
            return;
          }
          if (!applyPushedProjectionDelta(queryClient, sessionId, data.delta, pushed)) {
            // Not applicable here: read over HTTP instead.
            if (deltaWait !== null) runTranscript();
            return;
          }
          noteTranscriptDelta(sessionId, deltaRevision, "delta");
          // Newer rows, read at an older receipts commit than the inputs held.
          if (heldInputsBehind(queryClient, sessionId)) oweInputs();
          // Rows a wake carried may follow the revision this delta brought.
          if (drainWaitingRows()) {
            runTranscript();
            return;
          }
          if (!transcript.inFlight) armGapWait();
          // The rows are on the page (or were already). Stop waiting once
          // the held transcript reaches what the frames reported.
          if (deltaWait !== null && !behind(awaitedRevision)) {
            stopWaitingForDelta();
            for (const queryKey of transcriptRefreshQueryKeys) {
              void queryClient.invalidateQueries({ queryKey }, { cancelRefetch: false });
            }
            if (transcript.retirePreview && !transcript.inFlight) retireReplyPreview();
          }
        },
        onStateDelta: (data) => {
          armFreshnessDeadline();
          if (stateDeltaWaitTimer !== null) {
            window.clearTimeout(stateDeltaWaitTimer);
            stateDeltaWaitTimer = null;
          }
          const incoming = data.state.session;
          queryClient.setQueriesData<AgentSessionWorkspaceResponse>(
            { queryKey: ["agent-session-workspace", sessionId] },
            (current) => {
              if (!current) return current;
              const currentSeq = current.session.session_state?.commit_seq ?? 0;
              const incomingSeq = incoming.session_state?.commit_seq ?? 0;
              if (currentSeq > 0 && incomingSeq > 0 && incomingSeq < currentSeq) {
                return current;
              }
              // The lightweight stream sends null placeholders for workspace-only fields.
              // Only a full workspace read can clear these values.
              const updated = {
                ...incoming,
                usage_latest: incoming.usage_latest ?? current.session.usage_latest,
                sync_warning: incoming.sync_warning ?? current.session.sync_warning,
                goal: incoming.goal ?? current.session.goal,
                checklist: incoming.checklist ?? current.session.checklist,
                recap: incoming.recap ?? current.session.recap,
              };
              const mergedSession = heldPreview
                ? applyTranscriptPreviewToSession(updated, heldPreview)
                : updated;
              return {
                ...current,
                session: mergedSession,
                ...(typeof data.state.transcript_revision === "number"
                  ? { transcript_revision: data.state.transcript_revision }
                  : {}),
                ...(data.state.workspace_revision
                  ? { workspace_revision: data.state.workspace_revision }
                  : {}),
                thread: {
                  ...current.thread,
                  sessions: current.thread.sessions.map((item) =>
                    item.id === sessionId ? mergedSession : item,
                  ),
                },
              };
            },
          );
        },
        onError: () => {
          if (freshnessTimer !== null) {
            window.clearTimeout(freshnessTimer);
            freshnessTimer = null;
          }
          setStreamConnected(false);
        },
      },
      {
        previewKinds: ["thinking"],
        projectionDelta: true,
        wakeRows: true,
        includeState: true,
        // Skip the stream's initial invalidation only once this page holds a
        // workspace read of its own: a cache seed alone is stale paint, and
        // skipping on it once hid the event behind a notification. The server
        // does not yet compare the fingerprint below, so this ordering is the
        // guard. `replay_gap` always means "refresh the durable tail".
        skipInitial: workspaceReady,
        knownWorkspaceFingerprint: knownWorkspaceFingerprintRef.current,
        ...(streamEpochRef.current
          ? { streamEpoch: streamEpochRef.current }
          : {}),
      },
    );

    return () => {
      disposed = true;
      stopWatchingFirstRead();
      stopWatchingRestores();
      stopWatchingScrollBack();
      observeTranscriptRevisionRef.current = null;
      if (freshnessTimer !== null) window.clearTimeout(freshnessTimer);
      if (retryTimer !== null) window.clearTimeout(retryTimer);
      if (stateDeltaWaitTimer !== null) window.clearTimeout(stateDeltaWaitTimer);
      if (base.timer !== null) window.clearTimeout(base.timer);
      if (workers.timer !== null) window.clearTimeout(workers.timer);
      stopWaitingForDelta();
      stopGapWait();
      cleanup();
    };
  }, [
    sessionId,
    documentVisible,
    workspaceReady,
    queryClient,
    onlineEpoch,
    activityFeed,
    observeLive,
  ]);
  // A workspace snapshot reports the server's revision too: while the stream
  // is down it is the polled source, and it costs nothing when it is up.
  const workspaceTranscriptRevision =
    workspaceData?.transcript_revision ??
    workspaceData?.projection?.transcript_revision ??
    null;
  useEffect(() => {
    if (workspaceTranscriptRevision !== null) {
      observeTranscriptRevisionRef.current?.(workspaceTranscriptRevision);
    }
  }, [workspaceTranscriptRevision]);
  const rawSession = workspaceData?.session ?? null;
  const session = useMemo(
    () =>
      rawSession && streamTranscriptPreview !== undefined
        ? applyTranscriptPreviewToSession(rawSession, streamTranscriptPreview)
        : rawSession,
    [rawSession, streamTranscriptPreview],
  );
  const threadData = useMemo(() => {
    const rawThread = workspaceData?.thread ?? null;
    if (!rawThread || !sessionId || streamTranscriptPreview === undefined) {
      return rawThread;
    }
    return {
      ...rawThread,
      sessions: rawThread.sessions.map((item) =>
        item.id === sessionId
          ? applyTranscriptPreviewToSession(item, streamTranscriptPreview)
          : item,
      ),
    };
  }, [workspaceData?.thread, sessionId, streamTranscriptPreview]);
  const {
    data: projectionPagesData,
    isLoading: projectionLoading,
    error: projectionError,
    fetchPreviousPage,
    hasPreviousPage,
    isFetchingPreviousPage,
  } = useAgentSessionProjectionInfinite(sessionId, {
    limit: INITIAL_EVENTS_PAGE_SIZE,
    branch_mode: branchMode,
    enabled: Boolean(workspaceData),
    initialPage: workspaceData?.projection ?? null,
  });

  // Time live rows to the paint after the commit that holds them.
  useLayoutEffect(() => {
    if (sessionId) {
      noteTranscriptCommit(
        sessionId,
        heldTranscriptRevision(queryClient, sessionId),
      );
    }
  }, [projectionPagesData, sessionId, queryClient]);

  const [manualSelectedKey, setManualSelectedKey] = useState<string | null>(
    null,
  );
  // Tracks which key is actually visible after TimelinePane's local filtering
  const [filteredVisibleKey, setFilteredVisibleKey] = useState<
    string | null | undefined
  >(undefined);
  const [timelineListElement, setTimelineListElement] =
    useState<HTMLDivElement | null>(null);
  const highlightedEventRef = useRef<AgentEventId | null>(null);
  const autoScrolledSelectionRef = useRef(false);

  const registerTimelineList = useCallback((node: HTMLDivElement | null) => {
    setTimelineListElement((current) => (current === node ? current : node));
  }, []);

  const sortedProjectionPages = useMemo(() => {
    if (!projectionPagesData) return [];
    if (projectionPagesData.pages.some((page) => page.generation_id)) {
      return projectionPagesData.pages;
    }
    return [...projectionPagesData.pages].sort(
      (left, right) => (left.page_offset ?? 0) - (right.page_offset ?? 0),
    );
  }, [projectionPagesData]);

  // Rows that slid out of the tail window stay on a retained page
  // (stitchProjectionTail), so every row the page shows is in the pages.
  // Longhouse's own inputs come back among them, placed by the server; they
  // are drawn by the outbox where they stand, not by the transcript model.
  const {
    items: projectionItems,
    inputRows,
    order: transcriptOrder,
  } = useMemo(
    () => splitInputRows(mergeProjectionItems(sortedProjectionPages.flatMap((page) => page.items))),
    [sortedProjectionPages],
  );

  // Count rendered transcript entries (events and actions), not seam dividers.
  const loadedEntryCount = useMemo(
    () =>
      projectionItems.filter(
        (item) => item.kind === "event" || item.kind === "action",
      ).length,
    [projectionItems],
  );

  const totalEntries = useMemo(
    // The tail page is the one every refresh replaces, so it carries the
    // current counts; older pages keep the counts from when they loaded.
    () => sortedProjectionPages.at(-1)?.total ?? projectionItems.length,
    [projectionItems.length, sortedProjectionPages],
  );

  const abandonedEvents = useMemo(
    () => sortedProjectionPages.at(-1)?.abandoned_events ?? 0,
    [sortedProjectionPages],
  );

  const settleMode =
    (session?.session_state?.disposition?.state != null
      ? session.session_state.disposition.state === "closed"
      : session?.runtime_display?.lifecycle === "closed")
      ? "closed"
      : session?.provider === "cursor" && session?.session_state?.run?.lifecycle === "ended"
        ? "cursor_ended"
        : "open";
  const settledProjectionItems = useMemo(() => {
    if (settleMode === "open") return projectionItems;
    return settleRunningTools(projectionItems, session);
    // Re-settle only when projection items change or settleMode flips, not on
    // every fresh `session` JSON reference from a header refresh.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [projectionItems, settleMode]);

  const previewSessionId = session?.id ?? null;
  const previewPayload = session?.transcript_preview ?? null;
  const previewKey = useMemo(
    () =>
      previewPayload
        ? JSON.stringify([
            previewSessionId,
            previewPayload.event_id,
            previewPayload.kind ?? null,
            previewPayload.timestamp ?? null,
            previewPayload.text ?? null,
            previewPayload.tool_name ?? null,
            previewPayload.tool_call_id ?? null,
            previewPayload.tool_call_state ?? null,
            previewPayload.tool_output_text ?? null,
            previewPayload.is_provisional ?? null,
            previewPayload.is_stale ?? null,
          ])
        : null,
    [previewSessionId, previewPayload],
  );
  holdRowsRef.current = !rawSession?.provider || LIVE_ROW_PROVIDERS.has(rawSession.provider);
  // The server's read of this session joins what the stream sent; the merged
  // session may still carry the session just left for one render.
  const readPreview = rawSession?.id === sessionId ? (rawSession.transcript_preview ?? null) : null;
  useEffect(() => observeLive(readPreview), [readPreview, observeLive]);

  // The saved rows, then every live item they do not show yet. A call or a
  // thought is drawn from the stream for providers whose saved file lags
  // (OMP over Cursor writes nothing until the turn ends) and its saved row
  // replaces it under the same work row. A closed session runs nothing.
  const liveItems = useMemo(
    () => (live.sessionId === sessionId ? unsavedLive(live.held, settledProjectionItems) : []),
    [live, sessionId, settledProjectionItems],
  );
  // What the transcript now shows leaves the store, so it does not grow for the session's life.
  useEffect(() => {
    setLive((current) =>
      current.sessionId === sessionId && current.held !== liveItems && current.held.length > liveItems.length
        ? { sessionId, held: unsavedLive(current.held, settledProjectionItems) }
        : current,
    );
  }, [liveItems, sessionId, settledProjectionItems]);
  const liveThoughts = settleMode === "open";
  const liveRows = liveThoughts && LIVE_ROW_PROVIDERS.has(session?.provider ?? "");
  const runEnded = session?.session_state?.run?.lifecycle === "ended";
  const visibleProjectionItems = useMemo(
    () =>
      previewSessionId
        ? withLive(settledProjectionItems, liveItems, previewSessionId, {
            rows: liveRows,
            thoughts: liveThoughts,
            runEnded,
            provider: session?.provider,
          })
        : settledProjectionItems,
    [settledProjectionItems, liveItems, previewSessionId, liveRows, liveThoughts, runEnded, session?.provider],
  );
  const liveActivity = useMemo(
    () => ({
      thinkingAt: streamThinkingAt,
      call:
        previewKey !== null && previewPayload?.tool_name && shouldRenderTranscriptPreview(previewPayload)
          ? previewPayload
          : null,
    }),
    // eslint-disable-next-line react-hooks/exhaustive-deps -- previewKey is the payload's identity
    [streamThinkingAt, previewKey],
  );
  // Workers this session spawned. Hidden from the timeline by design, so the
  // transcript is the only place they surface — attached to the tool call that
  // spawned them rather than listed as separate sessions.
  const { data: subagentsData } = useQuery({
    queryKey: ["session-subagents", sessionId],
    queryFn: () => fetchSessionSubagents(sessionId as string),
    enabled: Boolean(sessionId),
    staleTime: 60_000,
  });
  const subagents = useMemo(
    () => subagentsData?.children ?? [],
    [subagentsData],
  );

  const model = useMemo(
    () => buildTimelineModel(visibleProjectionItems, subagents),
    [visibleProjectionItems, subagents],
  );
  const events = model.events;

  const threadSessions = useMemo(
    () => threadData?.sessions || (session ? [session] : []),
    [threadData, session],
  );

  const headSessionId =
    threadData?.head_session_id ||
    session?.thread_head_session_id ||
    session?.id ||
    null;

  const currentThreadSession = useMemo(
    () =>
      threadSessions.find((item) => item.id === session?.id) || session || null,
    [threadSessions, session],
  );

  const headThreadSession = useMemo(
    () =>
      threadSessions.find((item) => item.id === headSessionId) ||
      currentThreadSession,
    [threadSessions, headSessionId, currentThreadSession],
  );

  useEffect(() => {
    const pending = pendingRenderBeaconRef.current;
    if (!pending || pending.sessionId !== sessionId) return;
    if (!pending.latestEventEmittedAtMs) return;
    const latestEventIsRendered = events.some(
      (event) => event.id === pending.latestEventId,
    );
    if (!latestEventIsRendered) return;

    const caps = currentThreadSession?.capabilities;
    const managed = Boolean(
      caps && (caps.live_control_available || caps.host_reattach_available),
    );
    emitRenderBeacon({
      sessionId: pending.sessionId,
      latestEventId: pending.latestEventId,
      latestEventEmittedAtMs: pending.latestEventEmittedAtMs,
      managed,
      serverFanoutAtMs: pending.serverFanoutAtMs,
      clientReceivedAtMs: pending.clientReceivedAtMs,
      pubsubSeq: pending.pubsubSeq,
    });
    pendingRenderBeaconRef.current = null;
  }, [pendingRenderBeaconVersion, events, sessionId, currentThreadSession]);

  useEffect(() => {
    const pending = pendingStateRenderBeaconRef.current;
    if (!pending || pending.sessionId !== sessionId) return;
    const currentSession = workspaceData?.session;
    if (!currentSession) return;
    const renderedCommitSeq = currentSession?.session_state.commit_seq;
    if (
      renderedCommitSeq == null ||
      renderedCommitSeq < pending.catalogCommitSeq
    )
      return;

    const caps = currentSession?.capabilities;
    const managed = Boolean(
      caps && (caps.live_control_available || caps.host_reattach_available),
    );
    const observedAt = currentSession.session_state.activity.observed_at;
    emitStateRenderBeacon({
      sessionId: pending.sessionId,
      catalogCommitSeq: pending.catalogCommitSeq,
      statePhase: currentSession.session_state.activity.state,
      stateObservedAtMs: observedAt ? Date.parse(observedAt) : null,
      managed,
      serverFanoutAtMs: pending.serverFanoutAtMs,
      clientReceivedAtMs: pending.clientReceivedAtMs,
      pubsubSeq: pending.pubsubSeq,
    });
    pendingStateRenderBeaconRef.current = null;
  }, [pendingStateRenderBeaconVersion, sessionId, workspaceData?.session]);

  const isViewingHead =
    !!currentThreadSession &&
    !!headThreadSession &&
    currentThreadSession.id === headThreadSession.id;

  const resolvedHighlightEventId = useMemo(() => {
    if (highlightEventId == null) return null;
    return (
      events.find((event) => String(event.id) === String(highlightEventId))
        ?.id ?? null
    );
  }, [highlightEventId, events]);
  const hasHighlightEvent =
    highlightEventId == null || resolvedHighlightEventId != null;

  const highlightSelectionKey = useMemo(() => {
    if (highlightEventId == null || !hasHighlightEvent) {
      return null;
    }
    return resolvedHighlightEventId == null
      ? null
      : (model.eventIdToSelectionKey.get(resolvedHighlightEventId) ?? null);
  }, [
    highlightEventId,
    hasHighlightEvent,
    resolvedHighlightEventId,
    model.eventIdToSelectionKey,
  ]);

  const visibleManualSelectedKey = useMemo(() => {
    if (model.items.length === 0 || manualSelectedKey == null) {
      return null;
    }

    return model.items.some((item) =>
      timelineItemContainsSelection(item, manualSelectedKey),
    )
      ? manualSelectedKey
      : null;
  }, [model.items, manualSelectedKey]);

  const selectedKey = highlightSelectionKey ?? visibleManualSelectedKey;

  useEffect(() => {
    if (highlightEventId == null) return;
    if (hasHighlightEvent) return;
    if (!hasPreviousPage || isFetchingPreviousPage) return;
    void fetchPreviousPage();
  }, [
    highlightEventId,
    hasHighlightEvent,
    hasPreviousPage,
    isFetchingPreviousPage,
    fetchPreviousPage,
  ]);

  useEffect(() => {
    if (highlightEventId == null) return;
    if (!hasHighlightEvent) return;
    if (highlightedEventRef.current === highlightEventId) return;

    const rowId =
      resolvedHighlightEventId == null
        ? null
        : model.eventIdToRowId.get(resolvedHighlightEventId);

    let frameId: number | null = null;

    if (rowId) {
      const scrollToRow = () => {
        const target = document.getElementById(rowId);
        target?.scrollIntoView({ behavior: "smooth", block: "center" });
      };

      if (document.getElementById(rowId)) {
        scrollToRow();
      } else {
        frameId = window.requestAnimationFrame(scrollToRow);
      }
    }

    highlightedEventRef.current = highlightEventId;
    return () => {
      if (frameId != null) {
        window.cancelAnimationFrame(frameId);
      }
    };
  }, [
    highlightEventId,
    hasHighlightEvent,
    resolvedHighlightEventId,
    model.eventIdToRowId,
  ]);

  useEffect(() => {
    if (highlightEventId != null) return;
    if (projectionLoading) return;
    if (autoScrolledSelectionRef.current) return;
    if (model.items.length === 0) return;
    const fallbackItem =
      [...model.items]
        .reverse()
        .find((item) => getPreferredSelectionKey(item)) ?? null;
    const targetKey =
      selectedKey ||
      (fallbackItem ? getPreferredSelectionKey(fallbackItem) : null);
    const selection = targetKey
      ? (model.selectionMap.get(targetKey) ?? null)
      : null;

    if (selectedKey && !selection) return;

    let frameId: number | null = null;
    let attempts = 0;

    const tryScrollToSelection = () => {
      attempts += 1;

      if (!selectedKey) {
        // TimelinePane places the reader on open: the tail, or where they
        // left this session (timeline/readingMemory.ts).
        autoScrolledSelectionRef.current = true;
        return;
      } else {
        if (!selection) return;
        const target = document.getElementById(selection.rowId);
        if (target) {
          target.scrollIntoView({ behavior: "auto", block: "center" });
          autoScrolledSelectionRef.current = true;
          return;
        }

        if (attempts >= AUTO_SCROLL_MAX_ATTEMPTS) {
          return;
        }
      }

      frameId = window.requestAnimationFrame(tryScrollToSelection);
    };

    tryScrollToSelection();

    return () => {
      if (frameId != null) {
        window.cancelAnimationFrame(frameId);
      }
    };
  }, [
    highlightEventId,
    projectionLoading,
    selectedKey,
    model.items,
    model.selectionMap,
    timelineListElement,
  ]);

  // When TimelinePane reports a filtered visible key, use that for the inspector.
  // `undefined` means no filter callback has fired yet (treat as unfiltered).
  const effectiveSelectedKey =
    filteredVisibleKey === undefined ? selectedKey : filteredVisibleKey;

  const selectedSelection = useMemo(
    () =>
      effectiveSelectedKey
        ? (model.selectionMap.get(effectiveSelectedKey) ?? null)
        : null,
    [effectiveSelectedKey, model.selectionMap],
  );

  const selectKey = (key: string) => {
    setManualSelectedKey(key);
  };

  const handleVisibleSelectionChange = useCallback(
    (visibleKey: string | null) => {
      setFilteredVisibleKey(visibleKey);
    },
    [],
  );

  return {
    liveActivity,
    session,
    sessionLoading,
    sessionError,
    threadSessions,
    headSessionId,
    currentThreadSession,
    headThreadSession,
    isViewingHead,
    showAbandonedBranches,
    setShowAbandonedBranches,
    events,
    totalEntries,
    loadedEntryCount,
    abandonedEvents,
    eventsLoading: projectionLoading,
    eventsError: projectionError,
    controlOnly: workspaceData?.control_only ?? false,
    fetchPreviousPage,
    hasPreviousPage,
    isFetchingPreviousPage,
    items: model.items,
    inputRows,
    transcriptOrder,
    subagents,
    selectedKey,
    selectedSelection,
    selectKey,
    handleVisibleSelectionChange,
    registerTimelineList,
    streamConnected,
    activityFeed,
  };
}
