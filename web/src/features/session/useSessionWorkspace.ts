import { localDeadlineMs } from "@/shared/lib/dateUtils";
import { followWorkers, subagentRoster, withWorkerStatuses } from "./subagentRoster";
import { useReadJourney } from "../../shared/api/clientJourney";
import { useExpiryClock } from "@/shared/hooks/useActivityExpiryClock";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useAgentSessionWorkspace } from "@/shared/api/useAgentSessions";
import {
  followTranscript,
  heldTranscript,
  syncTranscript,
  transcriptQuery,
  type TranscriptFollower,
} from "@/shared/transcript/sync";
import { extendBy } from "@/shared/transcript/window";
import { splitInputRows } from "@/shared/session/model/inputRows";
import { useDocumentVisible } from "@/shared/hooks/useDocumentVisible";
import { useWindowActivity } from "@/shared/hooks/useWindowActivity";
import { useOnlineEpoch } from "./useOnlineEpoch";
import {
  emitRenderBeacon,
  emitStateRenderBeacon,
  recordServerClockSkew,
} from "./renderBeacon";
import { noteTranscriptCommit, noteTranscriptWake } from "./transcriptLatencyBeacon";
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
  unsavedLive,
  withLive,
  withLiveOutput,
  shouldRenderTranscriptPreview,
  timelineItemContainsSelection,
  transcriptPreviewKind,
} from "@/shared/session/model";
import {
  connectSessionWorkspaceStream,
  type AgentEventId,
  type AgentSession,
  type AgentSessionWorkspaceResponse,
  type SessionTranscriptPreview,
  fetchSessionSubagents,
} from "@/shared/api/agents";

const STREAM_FRAME_FRESHNESS_MS = 45_000;
// How long a wake marked "follows" waits for its pushed session state before
// reading the header over HTTP. Past this the push is late or lost.
const PUSHED_STATE_WAIT_MS = 2_000;
// How long a new reply waits for a read of the rows saved ahead of it. A read
// takes up to about 1.5 s, but one that keeps failing is retried without end:
// past this, showing the live text matters more than where it lands.
const WAITING_REPLY_MAX_MS = 2_000;
// Header refreshes start at most this often. A wake can arrive several times a
// second during a turn; once each header read took ~0.2 s the lane ran back to
// back (~2 reads a second per tab). The header is a status bar: a second of
// lag is invisible, and the transcript is asked for on its own.
export const BASE_REFRESH_MIN_INTERVAL_MS = 1_000;
const AUTO_SCROLL_MAX_ATTEMPTS = 12;
/** Fallback polling interval when SSE stream is disconnected.
 *  Short so a broken stream still delivers updates within SLA ceiling. */
const WORKSPACE_FALLBACK_REFRESH_MS =
  (typeof window !== "undefined" && window.__TEST_WORKSPACE_FALLBACK_MS__) ||
  5_000;
/** Console control-liveness poll cadence when the window is unfocused (ambient). */
const CONSOLE_AMBIENT_REFRESH_MS = 30_000;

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
  // replies, thoughts and calls.
  // Fed frame by frame, so two frames in one render both count; frames
  // that come before the session has loaded are held too.
  const [live, setLive] = useState<{ sessionId: string | null; held: readonly SessionTranscriptPreview[] }>({
    sessionId: null,
    held: [],
  });
  const observeLive = useCallback(
    (preview: SessionTranscriptPreview | null | undefined) => {
      setLive((current) => {
        const held = current.sessionId === sessionId ? current.held : [];
        const next = holdLive(held, preview);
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
    isLoading: sessionLoading,
    error: sessionError,
  } = useAgentSessionWorkspace(sessionId, {
    refetchInterval: (query) => {
      if (!documentVisible) {
        return false;
      }
      const currentSession = query.state.data?.session;
      if (currentSession && !shouldRefreshWorkspaceSession(currentSession)) {
        return false;
      }
      // Recover an initial read or a live session after a brief outage.
      if (query.state.error) {
        return WORKSPACE_FALLBACK_REFRESH_MS;
      }
      if (!currentSession) {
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
  const transcript = useQuery(transcriptQuery(queryClient, sessionId, branchMode));
  const transcriptWindow = transcript.data;
  const transcriptError = transcriptWindow ? null : transcript.error;
  useReadJourney("read", sessionId, transcript.isFetching, transcriptWindow !== undefined, transcriptError);
  const knownWorkspaceFingerprint =
    workspaceData?.workspace_revision?.fingerprint ?? null;
  const knownWorkspaceFingerprintRef = useRef(knownWorkspaceFingerprint);
  knownWorkspaceFingerprintRef.current = knownWorkspaceFingerprint;
  const workspaceReady = workspaceData !== undefined;

  // The transcript is asked for again on anything that may have changed it: a
  // stream frame, a new attach, the tab shown again, the network back. The
  // server's answer is the whole window, so nothing here decides which frames
  // matter or what they changed. (Pages that did froze on 2026-11-15 and
  // jumbled old rows into new ones on 2026-12-24.)
  const followerRef = useRef<TranscriptFollower | null>(null);
  useEffect(() => {
    if (!sessionId || !documentVisible) return;
    const follower = followTranscript(queryClient, sessionId, branchMode);
    followerRef.current = follower;
    // Held rows may be old. With none held this joins the opening read, and
    // keeps asking if that one fails.
    follower.changed();
    return () => {
      follower.stop();
      if (followerRef.current === follower) followerRef.current = null;
    };
  }, [sessionId, branchMode, documentVisible, onlineEpoch, queryClient]);

  // SSE stream subscription — refreshes queries on server-side change detection
  useEffect(() => {
    // Always reset connection state at effect entry; the replacement stream
    // hasn't confirmed yet, so the fallback poll should stay armed until the
    // fresh onConnected fires.
    setStreamConnected(false);

    if (!sessionId || !documentVisible) {
      return;
    }

    let disposed = false;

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
    // Set by an ingest that ended the live reply, until its saved rows show.
    let retirePreview = false;
    const retireReplyPreview = () => {
      if (disposed || !retirePreview) return;
      retirePreview = false;
      // An ingest that reports no preview retires live reply text, whose
      // durable copy is now on the page. A call or subagent stays: an ingest
      // says nothing about it (OMP writes a hidden line as each tool starts),
      // and its own end frame, reply text or the turn's end retires it.
      if (heldPreview && transcriptPreviewKind(heldPreview) !== "reply") return;
      // Nor does it take a live thought: the prompt's own ingest lands while thinking.
      applyStreamTranscriptPreview(null, { keepThinking: true });
    };
    // A reply that starts while the page is behind rows the host has announced
    // waits for them: they were saved before it, and drawn after it they push
    // it down (a steered message lands above the reply that answers it). A
    // reply already on the page keeps streaming.
    let announcedRevision = 0;
    let waitingReply: SessionTranscriptPreview | null = null;
    let waitingReplyTimer: number | null = null;
    const startsAheadOfRows = (preview: SessionTranscriptPreview | null) => {
      if (!preview || transcriptPreviewKind(preview) !== "reply") return false;
      if (
        heldPreview &&
        transcriptPreviewKind(heldPreview) === "reply" &&
        (preview.text ?? "").startsWith(heldPreview.text ?? "")
      ) return false;
      const held = heldTranscript(queryClient, sessionId)?.revision;
      return held !== undefined && announcedRevision > held;
    };
    const holdReply = (reply: SessionTranscriptPreview | null) => {
      waitingReply = reply;
      if (reply && waitingReplyTimer !== null) return;
      if (waitingReplyTimer !== null) window.clearTimeout(waitingReplyTimer);
      waitingReplyTimer = reply ? window.setTimeout(showWaitingReply, WAITING_REPLY_MAX_MS) : null;
    };
    // Runs when a read has covered what was announced, or the reply has waited
    // long enough: either way it waits for nothing announced so far.
    const showWaitingReply = () => {
      announcedRevision = 0;
      const reply = waitingReply;
      holdReply(null);
      if (disposed || !reply) return;
      retirePreview = false;
      applyStreamTranscriptPreview(reply);
    };
    const onRowsShown = () => {
      retireReplyPreview();
      showWaitingReply();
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

    function refreshLane(queryKey: readonly ["agent-session-workspace" | "session-subagents", string]) {
      let lastStartedAt = Number.NEGATIVE_INFINITY;
      let inFlight = false;
      let queued = false;
      let timer: number | null = null;
      const run = () => {
        if (disposed || timer !== null) return;
        if (inFlight) {
          queued = true;
          return;
        }
        const wait = lastStartedAt + BASE_REFRESH_MIN_INTERVAL_MS - Date.now();
        if (wait > 0) {
          timer = window.setTimeout(() => {
            timer = null;
            run();
          }, wait);
          return;
        }
        inFlight = true;
        // The initial load or a focus refetch may already be reading.
        // cancelRefetch: false joins it, so the change still needs a read.
        queued = queryClient.isFetching({ queryKey, type: "active" }) > 0;
        lastStartedAt = Date.now();
        void Promise.resolve(queryClient.invalidateQueries({ queryKey }, { cancelRefetch: false })).finally(() => {
          inFlight = false;
          if (queued) run();
        });
      };
      return { run, cancel: () => { if (timer !== null) window.clearTimeout(timer); } };
    }
    // Header and worker reads coalesce independently.
    const base = refreshLane(["agent-session-workspace", sessionId]);
    const workers = refreshLane(["session-subagents", sessionId]);

    const cleanup = connectSessionWorkspaceStream(
      sessionId,
      {
        onConnected: (data) => {
          streamEpochRef.current = data?.stream_epoch ?? null;
          recordServerClockSkew(data?.server_now_ms);
          armFreshnessDeadline();
          // Whatever changed while no stream was attached is in the next answer.
          followerRef.current?.changed();
        },
        onHeartbeat: () => {
          activityFeed.markHeartbeat();
          armFreshnessDeadline();
        },
        onReplayGap: () => {
          // Frames were lost, a worker's commit perhaps among them.
          followerRef.current?.changed();
          base.run();
          workers.run();
        },
        onWorkspaceChanged: (data) => {
          recordServerClockSkew(data?.server_now_ms);
          noteTranscriptWake(
            sessionId,
            data,
            heldTranscript(queryClient, sessionId)?.revision ?? null,
          );
          armFreshnessDeadline();
          announcedRevision = Math.max(announcedRevision, data.transcript_revision ?? 0);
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
          // A live preview is provisional text ahead of its durable write: alone
          // it says nothing about the transcript, so it neither reads it nor
          // re-reads the snapshot. The server may put one in the frame of a
          // saved change, and that frame has to be read for. The first frame of a
          // stream names no change, and attaching asked.
          const previewOnly =
            (!data.change_kind || data.change_kind === "transcript_preview") &&
            !((data.transcript_revision ?? 0) > (heldTranscript(queryClient, sessionId)?.revision ?? 0));
          const isThinking =
            data.transcript_preview?.kind === "thinking" &&
            shouldRenderTranscriptPreview(data.transcript_preview);
          if (isThinking && data.transcript_preview) {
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
            if (previewOnly) return;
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
          if (!isThinking && hasTranscriptPreview && (speaksForPreview || isFreshTranscriptPreview)) {
            if (transcriptPreview === null && data.change_kind === "ingest") {
              // The durable rows that replace the preview are not on the page
              // until the transcript round lands; clearing it now blanked the
              // live reply for a whole fetch.
              retirePreview = true;
              holdReply(null);
            } else if (startsAheadOfRows(transcriptPreview)) {
              holdReply(transcriptPreview);
            } else {
              retirePreview = false;
              holdReply(null);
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

          if (isFreshTranscriptPreview && previewOnly) return;
          // The parent's own transcript is often silent while it waits on its
          // workers, so their commits read the subagent list too.
          if (!data.change_kind || data.change_kind.startsWith("ingest")) workers.run();
          if (data.state_delta === "follows") {
            // Wait briefly for the pushed `state_delta` frame before falling
            // back to an HTTP `/workspace` refetch.
            if (stateDeltaWaitTimer === null) {
              stateDeltaWaitTimer = window.setTimeout(() => {
                stateDeltaWaitTimer = null;
                if (!disposed) base.run();
              }, PUSHED_STATE_WAIT_MS);
            }
          } else {
            if (stateDeltaWaitTimer !== null) {
              window.clearTimeout(stateDeltaWaitTimer);
              stateDeltaWaitTimer = null;
            }
            base.run();
          }
          followerRef.current?.changed({ revision: data.transcript_revision, shown: onRowsShown });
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
        includeState: true,
        // Skip only when the server confirms this read still matches.
        skipInitial: workspaceReady && !!knownWorkspaceFingerprintRef.current,
        knownWorkspaceFingerprint: knownWorkspaceFingerprintRef.current,
        ...(streamEpochRef.current
          ? { streamEpoch: streamEpochRef.current }
          : {}),
      },
    );

    return () => {
      disposed = true;
      if (freshnessTimer !== null) window.clearTimeout(freshnessTimer);
      if (stateDeltaWaitTimer !== null) window.clearTimeout(stateDeltaWaitTimer);
      holdReply(null);
      base.cancel();
      workers.cancel();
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
  // While the stream is down, the polled header says when to ask.
  const serverRevision = workspaceData?.transcript_revision ?? null;
  const heldRevision = transcriptWindow?.revision ?? null;
  useEffect(() => {
    if (serverRevision !== null && heldRevision !== null && serverRevision > heldRevision) {
      followerRef.current?.changed({ revision: serverRevision });
    }
  }, [serverRevision, heldRevision]);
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
  const [extending, setExtending] = useState(false);
  const extendingRef = useRef(false);
  /** Opens the window farther back. */
  const fetchPreviousPage = useCallback(async () => {
    const held = sessionId ? heldTranscript(queryClient, sessionId, branchMode) : undefined;
    if (!sessionId || !held?.hasOlder || extendingRef.current) return;
    extendingRef.current = true;
    setExtending(true);
    await syncTranscript(queryClient, sessionId, branchMode, { extend: extendBy(held) }).catch(() => undefined);
    extendingRef.current = false;
    setExtending(false);
  }, [queryClient, sessionId, branchMode]);
  /** Opens the window far enough back to hold a row; false when it is not in the session. */
  const reachEvent = useCallback(
    async (eventId: AgentEventId): Promise<boolean> => {
      if (!sessionId) return false;
      const { rows } = await syncTranscript(queryClient, sessionId, branchMode, { reach: String(eventId) });
      return rows.some(({ item }) => String(item.event?.id) === String(eventId));
    },
    [queryClient, sessionId, branchMode],
  );

  // Time live rows to the paint after the commit that holds them.
  useLayoutEffect(() => {
    if (sessionId) {
      noteTranscriptCommit(
        sessionId,
        transcriptWindow?.revision ?? null,
      );
    }
  }, [transcriptWindow, sessionId]);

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

  // Longhouse's own inputs come among the rows, placed by the server; they are
  // drawn by the outbox where they stand, not by the transcript model.
  const windowRows = transcriptWindow?.rows;
  const {
    items: projectionItems,
    inputRows,
    order: transcriptOrder,
  } = useMemo(() => splitInputRows((windowRows ?? []).map((row) => row.item)), [windowRows]);

  // Count rendered transcript entries (events and actions), not seam dividers.
  const loadedEntryCount = useMemo(
    () =>
      projectionItems.filter(
        (item) => item.kind === "event" || item.kind === "action",
      ).length,
    [projectionItems],
  );

  const totalEntries = transcriptWindow?.total ?? projectionItems.length;
  const abandonedEvents = transcriptWindow?.abandonedEvents ?? 0;

  const settleMode =
    (session?.session_state?.disposition?.state != null
      ? session.session_state.disposition.state === "closed"
      : session?.runtime_display?.lifecycle === "closed")
      ? "closed"
      : session?.provider === "cursor" && session?.session_state?.run?.lifecycle === "ended"
        ? "cursor_ended"
        : "open";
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
  // The server's read of this session joins what the stream sent; the merged
  // session may still carry the session just left for one render.
  const readPreview = rawSession?.id === sessionId ? (rawSession.transcript_preview ?? null) : null;
  useEffect(() => observeLive(readPreview), [readPreview, observeLive]);

  // The saved rows, then every live item they do not show yet: the transcript
  // is the one place the page says what the agent does, and a saved row
  // replaces its live one under the same work row (OMP over Cursor writes
  // nothing until the turn ends). A closed session runs nothing.
  const provider = session?.provider;
  const liveItems = useMemo(
    () => (live.sessionId === sessionId ? unsavedLive(live.held, projectionItems, provider) : []),
    [live, sessionId, projectionItems, provider],
  );
  // What the transcript now shows leaves the store, so it does not grow for the session's life.
  useEffect(() => {
    setLive((current) =>
      current.sessionId === sessionId && current.held !== liveItems && current.held.length > liveItems.length
        ? { sessionId, held: unsavedLive(current.held, projectionItems, provider) }
        : current,
    );
  }, [liveItems, sessionId, projectionItems, provider]);
  const activity = session?.session_state?.activity;
  const stoppedAt =
    session?.session_state?.run?.lifecycle === "ended"
      ? Number.POSITIVE_INFINITY
      : activity?.state === "quiescent"
        ? Date.parse(activity.observed_at ?? "") || 0
        : 0;
  const visibleProjectionItems = useMemo(
    () =>
      previewSessionId
        ? withLiveOutput(
            withLive(projectionItems, liveItems, previewSessionId, { repliesOnly: settleMode !== "open", stoppedAt, provider }),
            settleMode === "open" ? previewPayload : null,
          )
        : projectionItems,
    // eslint-disable-next-line react-hooks/exhaustive-deps -- previewKey is the payload's identity
    [projectionItems, liveItems, previewSessionId, stoppedAt, provider, settleMode, previewKey],
  );
  const { data: subagentsData } = useQuery({
    queryKey: ["session-subagents", sessionId],
    queryFn: ({ signal }) => fetchSessionSubagents(sessionId as string, signal),
    enabled: Boolean(sessionId),
    staleTime: 60_000,
    refetchInterval: (query) => {
      if (!documentVisible) return false;
      const now = Date.now();
      const active = followWorkers(session?.session_state.delegation, now)
        || query.state.data?.children?.some(child =>
          !child.finished && child.metadata?.live_valid_until && localDeadlineMs(child.metadata.live_valid_until) > now);
      return active ? 10_000 : false;
    },
  });
  const windows = useMemo(() => [
    ...(subagentsData?.children ?? []).map(child => child.metadata?.live_valid_until),
    session?.session_state.delegation?.valid_until,
  ], [session?.session_state.delegation?.valid_until, subagentsData]);
  const expiry = useExpiryClock(windows);
  const { subagents, workers } = useMemo(() => {
    const now = Math.max(Date.now(), expiry);
    const children = (subagentsData?.children ?? []).map(child => {
      const until = child.metadata?.live_valid_until;
      if (localDeadlineMs(until) > now || child.live_status === "failed" || child.live_status === "cancelled") return child;
      return { ...child, live_status: null };
    });
    const workers = subagentRoster(children, subagentsData?.child_references ?? [], session?.session_state.delegation, now, sessionId);
    return { subagents: withWorkerStatuses(children, workers), workers };
  }, [expiry, subagentsData, session?.session_state.delegation, sessionId]);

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

  const windowHeld = transcriptWindow !== undefined;
  useEffect(() => {
    if (highlightEventId == null || hasHighlightEvent || !windowHeld) return;
    let retry: number | undefined;
    let left = false;
    // Answered once per link: a row the session does not have stays unlinked.
    const reach = (failures: number) =>
      reachEvent(highlightEventId).catch(() => {
        if (!left) retry = window.setTimeout(() => void reach(failures + 1), Math.min(1_000 * 2 ** failures, 15_000));
      });
    void reach(0);
    return () => {
      left = true;
      window.clearTimeout(retry);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [highlightEventId, windowHeld, reachEvent]);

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
    if (!windowHeld) return;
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
    windowHeld,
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
    streamThinkingAt,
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
    eventsLoading: transcript.isLoading,
    eventsError: transcriptError,
    controlOnly: (workspaceData?.control_only ?? false) && transcriptWindow?.total === 0,
    fetchPreviousPage,
    hasPreviousPage: transcriptWindow?.hasOlder ?? false,
    isFetchingPreviousPage: extending,
    reachEvent,
    /** The rows shown are the server's, at least as new as the header beside them. */
    transcriptCurrent:
      transcriptWindow !== undefined &&
      !transcriptWindow.saved &&
      (serverRevision === null || transcriptWindow.revision >= serverRevision),
    items: model.items,
    inputRows,
    transcriptOrder,
    subagents,
    workers,
    selectedKey,
    selectedSelection,
    selectKey,
    handleVisibleSelectionChange,
    registerTimelineList,
    streamConnected,
    activityFeed,
  };
}
