/**
 * SessionDetailPage - Single-column session workspace.
 *
 * Layout:
 * - Header: back, title + identity subtitle, overflow menu
 * - Body: transcript fills viewport
 * - Dock: runtime strip (activity strip, elapsed, tail) + composer sticky at bottom
 * - Drawer (overlay): session context (metadata, branches, summary, attach debug)
 * - Telemetry panel only renders with ?debug=telemetry
 */

import { useCallback, useMemo, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  Navigate,
  useLocation,
  useNavigate,
  useParams,
  useSearchParams,
} from "react-router";
import { useVisibleUsage } from "@/shared/lib/useVisibleUsage";
import { toast } from "react-hot-toast";
import { parseUTC } from "@/shared/lib/dateUtils";
import { Button, EmptyState, Spinner } from "@/shared/ui";
import { SessionChat, type SessionChatTarget } from "./chat/SessionChat";
import { RoutePill } from "@/features/launch/ModelPicker";
import { getProviderLabel } from "@/shared/lib/providers";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";
import { SessionContextPane } from "./SessionContextPane";
import { DetailsModeProvider, DetailsSwitch } from "./detailsMode";
import { SessionInfoDrawer } from "./SessionInfoDrawer";
import { SessionOverflowMenu } from "./SessionOverflowMenu";
import { RenderTelemetryPanel } from "./RenderTelemetryPanel";
import { SessionPauseRequestPanel } from "./SessionPauseRequestPanel";
import { SessionRuntimeStrip } from "./SessionRuntimeStrip";
import {
  isUnexpectedResumeStop,
  ResumeSessionModal,
} from "./ResumeSessionModal";
import { BranchSessionCard, branchUnavailableNote } from "./BranchSessionCard";
import { deriveTurnOutline, mergeTurnOutline, TurnOutline, turnRowId, type TurnOutlineTurn } from "./TurnOutline";
import { useSessionTurnIndex } from "./useSessionTurnIndex";
import { useTurnSeek } from "./useTurnSeek";
import { useActiveTurn } from "./useActiveTurn";
import { SessionStateBadge } from "./SessionStateBadge";
import { SessionOpening } from "./SessionOpening";
import {
  buildSessionMetaItems,
  formatSessionCost,
  getSessionHeaderState,
  permissionModeLabel as formatPermissionMode,
} from "./sessionHeaderState";
import { Sparkline } from "@/shared/instruments/Sparkline";
import { ReadoutRail } from "@/shared/instruments/ReadoutRail";
import {
  bucketToolActivityByMinute,
  countToolCallsThisTurn,
  getRunningTurnStartMs,
  servedRunningCall,
} from "@/shared/instruments/toolActivity";
import {
  isSessionClosed,
  needsSessionAttention,
  resolveSessionRuntimeState,
  sessionHasFailedRun,
} from "@/shared/session/sessionRuntime";
import { TimelinePane } from "./TimelinePane";
import { useWallClock } from "@/shared/hooks/useWallClock";
import { useSessionWorkspace } from "./useSessionWorkspace";
import { useHeaderSlot } from "@/app/headerSlot";
import { useMediaQuery } from "@/shared/hooks/useMediaQuery";
import { useStoredState } from "@/shared/hooks/useStoredState";
import { GaugeIcon } from "@/shared/ui/icons";
import { SESSION_RAIL_EMPTY_PATH } from "./rail/SessionRailEmptyPane";
import { DisplaySettingsPopover } from "./display/DisplaySettingsPopover";
import { displaySettingsStyle } from "./display/displaySettings";
import { useDisplaySettings } from "./display/useDisplaySettings";
import { SessionGoalPopover } from "./SessionGoalPopover";
import { useReportActiveSession } from "./rail/sessionRailContext";
import { config } from "@/shared/lib/config";
import { useReadinessFlag } from "@/shared/lib/readiness-contract";
import { getSessionCardText } from "@/shared/session/sessionLabels";
import { useMarkSessionRead } from "./useMarkSessionRead";
import { useMarkSessionDone } from "@/features/timeline/useMarkSessionDone";
import {
  createSessionResumeIntent,
  fetchSessionContinuationTargets,
  respondToPauseRequest,
  setSessionTimelineVisibility,
  type AgentEventId,
  type PauseRequestResponseRequest,
  type SessionContinuationTarget,
  type SessionResumeIntent,
} from "@/shared/api/agents";
import { errorDetails } from "@/shared/ui/errorDetails";
import { useConfirm } from "@/shared/ui/confirm";
import { deleteSession } from "@/shared/api/userData";
import { ApiError, DEMO_READ_ONLY_MESSAGE } from "@/shared/api/base";
import {
  countTimelineItems,
  formatCompactTokens,
  formatTurnDuration,
  getSessionInteractionCapabilities,
  summarizeEditedFiles,
} from "@/shared/session/model";
import type { OutboxEntry } from "./OutboxRow";
import "./session-workspace.css";

const GENERIC_HOME_LABELS = new Set([
  "On this Mac",
  "Hosted",
  "Moved to cloud",
  "This machine",
]);

function SessionDetailWorkspaceRoute({
  highlightEventId,
  returnTo,
  sessionId,
  debugTelemetry,
}: {
  highlightEventId: AgentEventId | null;
  returnTo: string;
  sessionId: string | null;
  debugTelemetry: boolean;
}) {
  const navigate = useNavigate();
  const headerSlot = useHeaderSlot();
  const canPinTurns = useMediaQuery("(min-width: 1024px)");
  const [turnsPinned, setTurnsPinned] = useStoredState<boolean>(
    "longhouse.session.turnOutlinePinned",
    false,
    (raw) => (typeof raw === "boolean" ? raw : null),
  );
  // The readout panel (turn clock, context, tool calls, activity) is opt-in:
  // the header already carries the counts and state it used to repeat.
  const [readoutsOpen, setReadoutsOpen] = useStoredState<boolean>(
    "longhouse.session.readouts",
    false,
    (raw) => (typeof raw === "boolean" ? raw : null),
  );
  const display = useDisplaySettings();
  const displayStyle = useMemo(() => displaySettingsStyle(display.settings), [display.settings]);
  const workspace = useSessionWorkspace(sessionId, { highlightEventId });

  const {
    session,
    sessionLoading,
    sessionError,
    threadSessions,
    currentThreadSession,
    headThreadSession,
    isViewingHead,
    showAbandonedBranches,
    setShowAbandonedBranches,
    totalEntries,
    loadedEntryCount,
    events,
    items,
    subagents,
    eventsLoading,
    eventsError,
    controlOnly,
    fetchPreviousPage,
    hasPreviousPage,
    isFetchingPreviousPage,
    abandonedEvents,
    selectedKey,
    selectKey,
    handleVisibleSelectionChange,
    registerTimelineList,
    streamConnected,
    activityFeed,
  } = workspace;
  useVisibleUsage(
    `open_${session?.session_state.mode ?? "unknown"}`,
    session && session.id === sessionId && items.length > 0 ? session.id : null,
  );
  const nowMs = useWallClock(Boolean(session && !isSessionClosed(session)));
  const transcriptCounts = useMemo(() => countTimelineItems(items), [items]);
  // Phase 4 (Instruments): sparkline + readout-rail counts derived from
  // `items`. Hoisted above the sessionLoading/!session early returns below
  // (not alongside the rest of the rail wiring near workspaceClassName)
  // because a hook may never run conditionally — those earlier returns
  // would otherwise skip these useMemo calls on the loading render and
  // trip "Rendered more hooks than during the previous render" once the
  // session loads.
  const headerActivityBuckets = useMemo(
    () => (readoutsOpen ? bucketToolActivityByMinute(items, nowMs, 30) : []),
    [readoutsOpen, items, nowMs],
  );
  // null (not 0) when there are no tool calls this turn, so the readout
  // rail omits the row entirely on an empty thread rather than showing "0".
  const toolCallsThisTurn = useMemo(() => {
    const count = countToolCallsThisTurn(items);
    return count > 0 ? count : null;
  }, [items]);
  const goalTurnCount = useMemo(() => {
    const goalAt = session?.goal?.at;
    if (!goalAt || !items.length) return null;
    const goalStartMs = parseUTC(goalAt).getTime();
    if (!Number.isFinite(goalStartMs)) return null;
    let count = 0;
    for (const item of items) {
      if (item.kind !== "message" || item.event.role !== "assistant") continue;
      const ts = parseUTC(item.event.timestamp).getTime();
      if (Number.isFinite(ts) && ts >= goalStartMs) count += 1;
    }
    return count > 0 ? count : null;
  }, [session?.goal?.at, items]);
  // SessionChat owns the send pipeline; the header goal popover's End goal
  // action rides it through this registration.
  const [goalEndAction, setGoalEndAction] = useState<((text: string) => Promise<void>) | null>(null);
  const handleGoalEndActionChange = useCallback(
    (action: ((text: string) => Promise<void>) | null) => {
      setGoalEndAction(() => action);
    },
    [],
  );
  // The server's lead running call; transcript evidence, so it speaks only
  // while the activity axis says a tool runs.
  const waitingOn =
    session?.session_state?.activity?.state === "executing" ? servedRunningCall(session.session_state) : null;
  // The one turn-elapsed anchor shared by the header, the composer clock
  // (SessionChat reads the same served value), and the readout rail's Turn
  // readout below — see getRunningTurnStartMs for why this replaces
  // activity.observed_at.
  const turnStartMs = useMemo(
    () => getRunningTurnStartMs(session?.session_state, items),
    [session?.session_state, items],
  );
  // Item 7: the turn outline column. The server's turn index covers the whole
  // session; the loaded thread covers its own window and anything newer.
  const loadedTurns = useMemo(() => deriveTurnOutline(items), [items]);
  const indexedTurns = useSessionTurnIndex(sessionId, showAbandonedBranches ? "all" : "head", loadedTurns);
  const loadedFromMs = useMemo(() => {
    if (events.length === 0) return Number.POSITIVE_INFINITY;
    if (!hasPreviousPage && !eventsLoading) return Number.NEGATIVE_INFINITY;
    return events.reduce(
      (oldest, event) => Math.min(oldest, parseUTC(event.timestamp).getTime()),
      Number.POSITIVE_INFINITY,
    );
  }, [events, hasPreviousPage, eventsLoading]);
  const turns = useMemo(
    () => mergeTurnOutline(indexedTurns, loadedTurns, loadedFromMs),
    [indexedTurns, loadedTurns, loadedFromMs],
  );
  // The outline follows the reader: the turn in view (scroll-spy over the
  // transcript list), or the one they just clicked until they scroll again.
  const [timelineList, setTimelineList] = useState<HTMLDivElement | null>(null);
  const attachTimelineList = useCallback(
    (node: HTMLDivElement | null) => {
      setTimelineList(node);
      registerTimelineList(node);
    },
    [registerTimelineList],
  );
  const { activeKey: activeTurnKey, pin: pinTurn } = useActiveTurn(timelineList);
  const scrollToTurn = useCallback(
    (eventId: AgentEventId): boolean => {
      const row = document.getElementById(turnRowId(eventId));
      if (!row) return false;
      selectKey(`message:${eventId}`);
      pinTurn(eventId);
      row.scrollIntoView({ behavior: "smooth", block: "start" });
      return true;
    },
    [selectKey, pinTurn],
  );
  const { seek: seekTurn } = useTurnSeek({
    events,
    hasPreviousPage,
    isFetchingPreviousPage,
    fetchPreviousPage,
    scrollToTurn,
  });
  const handleSelectTurn = useCallback((turn: TurnOutlineTurn) => seekTurn(turn.eventId), [seekTurn]);

  // Read-on-open acknowledgement for Console results
  // (console-unread-acknowledgement spec).
  useMarkSessionRead({
    sessionId,
    sessionState: session?.session_state,
  });
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [branchModalOpen, setBranchModalOpen] = useState(false);
  const [recapDismissedKey, setRecapDismissedKey] = useState<string | null>(null);
  const [recapExpanded, setRecapExpanded] = useState(false);
  const editedFilesSummary = useMemo(() => summarizeEditedFiles(items), [items]);
  // Sends the composer owns but the transcript renders at its tail.
  const [outboxEntries, setOutboxEntries] = useState<OutboxEntry[]>([]);

  const navigateToSession = (nextSessionId: string, options?: { replace?: boolean }) => {
    navigate(`/timeline/${nextSessionId}`, {
      replace: options?.replace ?? nextSessionId === session?.id,
      state: { from: returnTo },
    });
  };

  const handleBack = useCallback(() => {
    navigate(returnTo);
  }, [navigate, returnTo]);
  const queryClient = useQueryClient();
  const { markDone, reopenSession } = useMarkSessionDone();
  const [hidingSession, setHidingSession] = useState(false);
  const [deletingSession, setDeletingSession] = useState(false);
  const confirm = useConfirm();
  const [markingDone, setMarkingDone] = useState(false);
  const railBesidePage = !useMediaQuery("(max-width: 767px)");
  const [resumeLoading, setResumeLoading] = useState(false);
  const [resumeIntent, setResumeIntent] = useState<SessionResumeIntent | null>(
    null,
  );

  const isConsoleSession = session?.session_state.mode === "console";
  const isConsoleOpen =
    isConsoleSession &&
    session?.session_state.disposition.state !== "closed" &&
    session?.session_state.working_set === "open";
  const consoleBusyReason = (() => {
    if (!session || !isConsoleOpen) return null;
    const facts = session.session_state;
    if (facts.pending_interaction != null) return "Answer the pending prompt first";
    const act = facts.activity.state;
    if (act === "thinking" || act === "executing") return "Wait for the current turn to finish";
    const evidenceExpired = act === "unknown" && facts.activity.raw_kind != null;
    if ((facts.run?.lifecycle === "starting" || facts.run?.lifecycle === "running") && !evidenceExpired) {
      return "Wait for the current turn to finish";
    }
    return null;
  })();

  const handleMarkDone = useCallback(async () => {
    if (!session || markingDone || consoleBusyReason) return;
    if (config.demoMode) {
      toast(DEMO_READ_ONLY_MESSAGE);
      return;
    }
    setMarkingDone(true);
    try {
      const sessionId = session.id;
      const ok = await markDone(sessionId, session.session_state.last_result_at ?? null, {
        // Done navigates away from the session, so Undo brings it back into
        // the main pane, not just back into the rail's Open list.
        onUndo: () =>
          navigate(`/timeline/${sessionId}`, { replace: true, state: { from: returnTo } }),
      });
      // Wherever the rail sits beside the page, close the session but stay
      // put: the rail keeps its place and the user picks the next session
      // from it. On a phone the rail lives in the menu drawer, so go back to
      // the list instead.
      if (ok && railBesidePage) {
        navigate(SESSION_RAIL_EMPTY_PATH, { replace: true, state: { from: returnTo } });
      } else if (ok) {
        handleBack();
      }
    } finally {
      setMarkingDone(false);
    }
  }, [consoleBusyReason, handleBack, markDone, markingDone, navigate, railBesidePage, returnTo, session]);

  const handleReopenSession = useCallback(async () => {
    if (!session || markingDone) return;
    if (config.demoMode) {
      toast(DEMO_READ_ONLY_MESSAGE);
      return;
    }
    setMarkingDone(true);
    try {
      await reopenSession(session.id);
    } finally {
      setMarkingDone(false);
    }
  }, [markingDone, reopenSession, session]);

  const handleTimelineVisibility = useCallback(async () => {
    if (!session || hidingSession) return;
    if (config.demoMode) {
      toast(DEMO_READ_ONLY_MESSAGE);
      return;
    }
    setHidingSession(true);
    try {
      const hidden = !session.user_hidden_from_timeline;
      await setSessionTimelineVisibility(session.id, hidden);
      queryClient.invalidateQueries({ queryKey: ["agent-sessions"] });
      queryClient.invalidateQueries({
        queryKey: ["agent-session-workspace", session.id],
      });
      toast.success(
        hidden
          ? "Session hidden from timeline"
          : "Session restored to timeline",
      );
      if (hidden) handleBack();
    } catch {
      toast.error("Failed to update timeline visibility");
    } finally {
      setHidingSession(false);
    }
  }, [session, hidingSession, queryClient, handleBack]);

  const continuationTargetSessionId = (currentThreadSession?.id || session?.id) ?? null;
  const { data: continuationTargetsData } = useQuery({
    queryKey: ["session-continuation-targets", continuationTargetSessionId],
    queryFn: async () => {
      if (!continuationTargetSessionId) {
        return null;
      }
      // Do not swallow transient fetch errors to null: TanStack Query keeps the
      // previous target list intact when a background refetch fails instead of
      // wiping targets and dropping an active machine relocation.
      return await fetchSessionContinuationTargets(continuationTargetSessionId);
    },
    enabled: Boolean(continuationTargetSessionId) && !config.demoMode,
    staleTime: 15_000,
    retry: false,
  });
  const continuationTargets: SessionContinuationTarget[] =
    continuationTargetsData?.targets ?? [];

  const handleDeleteSession = useCallback(async () => {
    if (!session || deletingSession) return;
    if (config.demoMode) {
      toast(DEMO_READ_ONLY_MESSAGE);
      return;
    }
    const confirmed = await confirm({
      title: "Delete this session permanently?",
      message:
        "This removes the session's transcript, images and search entries from Longhouse. It also deletes any data export you made, because an export holds a copy. It cannot be undone. Files on your own machines are not touched, and backups expire on their normal schedule. If the session is still running, the agent keeps running on your machine until you stop it, and Longhouse no longer records it.",
      confirmLabel: "Delete session",
      cancelLabel: "Keep",
      variant: "danger",
    });
    if (!confirmed) return;
    setDeletingSession(true);
    try {
      const result = await deleteSession(session.id);
      queryClient.removeQueries({ queryKey: ["agent-session-workspace", session.id] });
      queryClient.invalidateQueries({ queryKey: ["agent-sessions"] });
      if (result.complete) {
        toast.success("Session deleted");
      } else {
        toast.error(`Session deleted, but some data is still in place: ${result.partial.join("; ")}`);
      }
      handleBack();
    } catch (error) {
      toast.error(error instanceof ApiError ? error.message : "Couldn't delete the session");
    } finally {
      setDeletingSession(false);
    }
  }, [confirm, deletingSession, handleBack, queryClient, session]);

  const handleResume = useCallback(async () => {
    if (!session || resumeLoading) return;
    setResumeLoading(true);
    try {
      setResumeIntent(await createSessionResumeIntent(session.id));
    } catch (error) {
      toast.error(
        error instanceof ApiError ? error.message : "Couldn't prepare Resume",
      );
    } finally {
      setResumeLoading(false);
    }
  }, [session, resumeLoading]);

  // Read the canonical launch fact, not the top-level compat alias. Two
  // spellings of one readiness row is what let this banner and the interaction
  // reducer disagree about whether a starting session was starting.
  const launchFacts = session?.session_state?.launch ?? null;

  const refreshSessionQueries = useCallback(
    (targetSessionId: string) => {
      queryClient.invalidateQueries({
        queryKey: ["agent-session-workspace", targetSessionId],
      });
      queryClient.invalidateQueries({ queryKey: ["agent-sessions"] });
    },
    [queryClient],
  );

  // Tell the rail what this session looks like right now, so it can show it
  // even when it is not among the recent sessions the rail lists.
  const railReport = useMemo(() => {
    if (!session) return null;
    const state = getSessionHeaderState(session, nowMs, turnStartMs);
    const primary = session.session_state.presentation.primary;
    const needsUser = needsSessionAttention(session);
    const failed = sessionHasFailedRun(session);
    return {
      id: session.id,
      title: getSessionCardText(session, { titleMaxChars: 80 }).title,
      provider: session.provider ?? null,
      host: session.control?.device_id?.trim() || session.device_id || null,
      stateText: failed && !needsUser && primary?.key === "ended" ? "Run failed" : state.text,
      tone: state.tone,
      statusKey: primary?.key ?? null,
      needsUser,
      failed,
      open: session.session_state.disposition.state !== "closed" && session.session_state.working_set === "open",
      goal: session.goal ?? null,
    };
  }, [session, nowMs, turnStartMs]);
  useReportActiveSession(railReport);

  const workspaceReady = !sessionLoading && !eventsLoading;

  useReadinessFlag({
    ready: workspaceReady,
    screenshotReady: workspaceReady,
  });

  // The frame after the click: the title bar from the Timeline's data and
  // placeholder rows, never a blank page or a lone spinner.
  if (sessionLoading) {
    return <SessionOpening sessionId={sessionId} headerTarget={headerSlot} onBack={handleBack} />;
  }

  // A failed background refresh (a deploy restart answers 502 for a few
  // seconds) keeps the loaded session on screen; only a session that never
  // loaded becomes an error page.
  if (!session) {
    return (
      <div className="session-workspace-route session-workspace-route--empty">
        <EmptyState
          variant="error"
          title="Couldn't open this session"
          description="Longhouse couldn't load this session. It may have been removed, or the server may be restarting."
          details={errorDetails(sessionError)}
          action={
            <Button variant="primary" onClick={handleBack}>
              Back to Timeline
            </Button>
          }
        />
      </div>
    );
  }

  const title = getSessionCardText(session, { titleMaxChars: 96 }).title;
  const displaySession = session;

  const branchSourceSession = currentThreadSession || session;
  const interaction = getSessionInteractionCapabilities({
    session: branchSourceSession,
  });
  // A failed-run primary means no current interaction owns the composer.
  const activePauseRequest =
    !sessionHasFailedRun(branchSourceSession) &&
    branchSourceSession.session_state.pending_interaction != null &&
    branchSourceSession.runtime_display?.pause_request?.status === "pending"
      ? branchSourceSession.runtime_display.pause_request
      : null;
  const resumeAvailable =
    !activePauseRequest &&
    isViewingHead &&
    branchSourceSession.session_state.control.actions.resume.state ===
      "available";
  const resumeHostLabel =
    branchSourceSession.control?.device_id?.trim() ||
    branchSourceSession.device_id ||
    "the original machine";
  const composerDisabledReason = activePauseRequest
    ? activePauseRequest.can_respond
      ? "Answer the provider question above before sending another prompt."
      : "Answer the provider question in the terminal before sending another prompt."
    : interaction.mode === "managed_local"
      ? null
      : resumeAvailable
        ? `This run has ended. To continue the same conversation, run the resume command in a terminal on ${resumeHostLabel}.`
        : interaction.composerDisabledReason;

  const sessionChatTarget: SessionChatTarget = {
    id: branchSourceSession.id,
    project: branchSourceSession.project,
    provider: branchSourceSession.provider,
    device_id: branchSourceSession.device_id,
    cwd: branchSourceSession.cwd ?? null,
    worktree: branchSourceSession.worktree ?? displaySession.worktree,
    selected_model: branchSourceSession.selected_model,
    selected_effort: branchSourceSession.selected_effort,
    usage_latest: branchSourceSession.usage_latest,
    capabilities: branchSourceSession.capabilities,
    origin_kind: branchSourceSession.origin_kind,
    session_state: branchSourceSession.session_state,
    pending_background_agent_count: branchSourceSession.pending_background_agent_count,
    checklist: branchSourceSession.checklist,
    goal: branchSourceSession.goal,
  };
  const runtimeHostLabel =
    displaySession.control?.device_id?.trim() ||
    displaySession.device_id ||
    "the original machine";
  // Who and where, once, under the title. The host is only named when the
  // server actually recorded a machine; home_label can be a phrase such as
  // "On this Mac", and a placeholder would claim a machine. Same order as
  // iOS (sessionIdentityHost): the recorded device before the home label.
  const identityHost =
    displaySession.control?.device_id?.trim() ||
    [displaySession.device_id, displaySession.home_label]
      .map((candidate) => candidate?.trim() || null)
      .find((candidate) => candidate && !GENERIC_HOME_LABELS.has(candidate)) ||
    null;
  const usageLabel = displaySession.usage_latest?.label ?? null;
  const runtime = resolveSessionRuntimeState(displaySession);
  const headerState = getSessionHeaderState(displaySession, nowMs, turnStartMs);
  const hasPlumbingWarning =
    displaySession.session_state.host.state !== "online" ||
    displaySession.session_state.transcript.convergence === "lagging";
  // Passive work belongs in the header even when the roster is visible.
  // The user can scroll away from the turn that launched it.
  const showHeaderState =
    controlOnly ||
    Boolean(composerDisabledReason) ||
    headerState.tone !== "live" ||
    hasPlumbingWarning;
  const totalMessages = Math.max(
    (displaySession.user_messages ?? 0) + (displaySession.assistant_messages ?? 0),
    transcriptCounts.messages,
  );
  const totalToolCalls = Math.max(displaySession.tool_calls ?? 0, transcriptCounts.toolCalls);
  // Plain items, " · "-joined. Counts prefer the session's own totals so a
  // partly loaded transcript does not shrink them.
  const metaItems = buildSessionMetaItems({
    provider: interaction.providerLabel || null,
    project: displaySession.project?.trim() || null,
    host: identityHost,
    messages: totalMessages,
    toolCalls: totalToolCalls,
  });
  const coreMetaItems = buildSessionMetaItems({
    provider: interaction.providerLabel || null,
    project: displaySession.project?.trim() || null,
    host: identityHost,
    messages: 0,
    toolCalls: 0,
  });
  // Prefer explicit session selection, falling back to structured usage_latest
  // so header HUD, composer capsule, and context pane agree on one precedence rule.
  const effortLabel =
    displaySession.selected_effort?.trim() || displaySession.usage_latest?.effort?.trim() || null;
  const upstreamRouteLabel = displaySession.usage_latest?.upstream_provider?.trim() || null;
  const structuredModelLabel = displaySession.usage_latest?.model_label?.trim() || null;
  const usageSegments = (
    usageLabel
      ? usageLabel
          .split(" · ")
          .map((segment) => segment.trim())
          .filter(Boolean)
      : []
  ).filter(
    (segment, index) =>
      !(effortLabel && index <= 2 && segment === effortLabel) &&
      !(upstreamRouteLabel && index <= 2 && segment === upstreamRouteLabel),
  );
  const primaryModelLabel =
    structuredModelLabel ?? (usageSegments[0] && !/\bctx\b/i.test(usageSegments[0]) ? usageSegments[0] : usageSegments[0] ?? null);
  const secondaryUsageLabel =
    usageSegments.length > 1 ? usageSegments.slice(1).join(" · ") : null;
  const identityLabel = [...metaItems, ...(usageLabel ? [usageLabel] : [])].join(" · ") || null;
  const contextTokens = displaySession.usage_latest?.context_tokens ?? null;
  const contextWindow = displaySession.usage_latest?.context_window ?? null;
  const compactionThreshold = displaySession.usage_latest?.compaction_threshold ?? null;
  const compactionPercent =
    contextTokens != null && compactionThreshold != null && compactionThreshold > 0
      ? Math.round((contextTokens / compactionThreshold) * 100)
      : null;
  const explicitUsedPercent = displaySession.usage_latest?.used_percent ?? null;
  // A ring only when the window is known; otherwise the label's "267k ctx"
  // stands alone and nothing guesses a denominator.
  const contextFraction =
    explicitUsedPercent != null && Number.isFinite(explicitUsedPercent)
      ? Math.min(1, Math.max(0, explicitUsedPercent / 100))
      : contextTokens != null && contextWindow != null && contextWindow > 0
        ? Math.min(1, Math.max(0, contextTokens / contextWindow))
        : null;
  const contextPercentLabel =
    contextFraction != null && contextWindow != null && contextWindow > 0
      ? `${Math.round(contextFraction * 100)}% of ${formatCompactTokens(contextWindow)}`
      : null;
  const costUsd = displaySession.usage_latest?.cost_usd ?? null;
  const costLabel = formatSessionCost(costUsd);
  const cumulativeDurationMs = displaySession.usage_latest?.cumulative_duration_ms ?? null;
  const cumulativeDurationLabel =
    typeof cumulativeDurationMs === "number" &&
    Number.isFinite(cumulativeDurationMs) &&
    cumulativeDurationMs > 0
      ? formatTurnDuration(cumulativeDurationMs)
      : null;
  const highRateLimits = (displaySession.usage_latest?.rate_limits ?? []).filter(
    (limit) => typeof limit.percent_used === "number" && limit.percent_used >= 75,
  );
  const cwdLeaf = displaySession.cwd
    ? displaySession.cwd.split("/").filter(Boolean).pop() ?? null
    : null;
  const projectName = displaySession.project?.trim() || null;
  const distinctCwdLeaf =
    cwdLeaf && (!projectName || cwdLeaf.toLowerCase() !== projectName.toLowerCase())
      ? cwdLeaf
      : null;
  const worktreeName = displaySession.worktree?.name?.trim() || null;
  const gitBranch = displaySession.worktree?.branch?.trim() || displaySession.git_branch?.trim() || null;
  const branchMatchesWorktree =
    Boolean(worktreeName && gitBranch) &&
    (gitBranch!.toLowerCase() === worktreeName!.toLowerCase() ||
      gitBranch!.split("/").pop()?.toLowerCase() === worktreeName!.toLowerCase());
  const gitContextLabel = [
    distinctCwdLeaf,
    !branchMatchesWorktree && gitBranch ? `git:(${gitBranch})` : null,
    worktreeName ? `wt:${worktreeName}` : null,
  ]
    .filter(Boolean)
    .join(" ");
  const permissionMode = displaySession.permission_mode?.trim();
  const permissionModeRaw = permissionMode === "bypass" ? "bypassPermissions" : permissionMode;
  const permissionModeLabel = formatPermissionMode(permissionModeRaw);
  const sessionCronCount = displaySession.session_crons?.length ?? 0;
  const ctxUsageSegment = usageSegments.find((segment) => /\bctx\b/i.test(segment)) ?? null;
  const usageTriggerLabel = contextPercentLabel ?? ctxUsageSegment ?? primaryModelLabel;
  const hasUsageTrigger = Boolean(usageLabel || contextPercentLabel || costLabel);
  const showHeaderModel = Boolean(
    primaryModelLabel && (!hasUsageTrigger || usageTriggerLabel !== primaryModelLabel),
  );
  const hasPrecedingHeaderMeta = Boolean(
    coreMetaItems.length > 0 ||
      showHeaderModel ||
      gitContextLabel ||
      permissionModeLabel ||
      highRateLimits.length > 0,
  );
  const hasPopoverDetails = Boolean(
    costLabel ||
      totalMessages > 0 ||
      totalToolCalls > 0 ||
      editedFilesSummary.fileCount > 0 ||
      secondaryUsageLabel ||
      compactionThreshold ||
      cumulativeDurationLabel ||
      sessionCronCount > 0 ||
      (displaySession.usage_latest?.rate_limits?.length ?? 0) > 0,
  );
  const recapKey = displaySession.recap?.text
    ? `${displaySession.recap.at ?? ""}|${displaySession.recap.text}`
    : null;
  const showAwayRecap =
    Boolean(displaySession.recap?.text) && recapDismissedKey !== recapKey;
  const showAttentionBanner =
    displaySession.session_state.disposition.state === "open" &&
    (Boolean(activePauseRequest) || needsSessionAttention(displaySession));
  // The branch form sits beside Resume in the Run ended notice. A refusal gets
  // words only when `branchUnavailableNote` has some; see there for which.
  const branchAction = branchSourceSession.session_state.control.actions.branch;
  // Served from the live thread edge before a branch has shipped, and from the
  // same edge afterwards, so the relationship is visible for the whole life of
  // the child rather than appearing once its first transcript lands.
  const isContinuation =
    displaySession.continuation_kind === "continuation";
  const parentAgent = threadSessions.find((item) => item.id === displaySession.continued_from_session_id)?.provider;
  const branchedFromSessionId =
    displaySession.continuation_kind === "fork" || isContinuation
      ? displaySession.continued_from_session_id
      : null;
  const continuedToHeadSessionId =
    displaySession.thread_head_session_id &&
    displaySession.thread_head_session_id !== displaySession.id
      ? displaySession.thread_head_session_id
      : null;
  const branchAvailable = branchAction?.state === "available";
  const showBranchCard =
    isViewingHead &&
    branchSourceSession.session_state.run?.lifecycle === "ended" &&
    branchSourceSession.session_state.mode === "helm" &&
    (branchAvailable || branchUnavailableNote(branchAction?.reason) !== null);
  // Phase 4 (Instruments): "Turn" readout data — the sparkline/tool-call/
  // waiting-on useMemos live above, before the early returns; this part is
  // plain per-render arithmetic on `displaySession`, not a hook, so it's
  // fine here.
  const turnLive = headerState.tone === "live";
  const lastTurn = turns.length > 0 ? turns[turns.length - 1] : null;
  const runningTurnKey = turnLive ? (lastTurn?.key ?? null) : null;
  const currentTurnKey = activeTurnKey;
  const turnElapsedSeconds =
    turnLive && turnStartMs != null
      ? Math.max(0, Math.floor((nowMs - turnStartMs) / 1_000))
      : null;
  const lastTurnSeconds = displaySession.last_turn
    ? Math.round(displaySession.last_turn.duration_ms / 1_000)
    : null;
  // While running: elapsed so far. Otherwise: the most recently finished
  // turn's real duration, never a fabricated "since idle" value.
  const turnSeconds = turnElapsedSeconds ?? lastTurnSeconds;

  // Right-edge turn ticks + hover card by default, or docked right drawer when
  // pinned on desktop viewports. Keeps the left session rail spatially stable.
  const showPinnedTurns = turnsPinned && canPinTurns && turns.length >= 2;
  const pinnedTurnOutline = showPinnedTurns ? (
    <TurnOutline
      mode="pinned"
      turns={turns}
      runningTurnKey={runningTurnKey}
      currentTurnKey={currentTurnKey}
      onSelectTurn={handleSelectTurn}
      onPinnedChange={setTurnsPinned}
    />
  ) : undefined;
  const floatingTurnTicks = !showPinnedTurns ? (
    <TurnOutline
      mode="ticks"
      turns={turns}
      runningTurnKey={runningTurnKey}
      currentTurnKey={currentTurnKey}
      onSelectTurn={handleSelectTurn}
      canPin={canPinTurns}
      onPinnedChange={setTurnsPinned}
      scrollContainer={timelineList}
    />
  ) : undefined;

  const workspaceClassName = [
    "session-workspace-route",
    "session-workspace-route--single-column",
    `session-workspace-route--tone-${runtime.tone}`,
    interaction.isManagedLocalSession
      ? "session-workspace-route--managed"
      : "session-workspace-route--unmanaged",
    readoutsOpen ? "session-workspace-route--readouts" : null,
  ]
    .filter(Boolean)
    .join(" ");

  const launchPendingBanner = (() => {
    const state = launchFacts?.state ?? null;
    if (state === "pending" || state === "dispatched") {
      return (
        <div
          className="launch-pending-banner"
          role="status"
          data-testid="launch-pending-banner"
        >
          <Spinner size="sm" />
          <span>
            Starting session on {runtimeHostLabel}…{" "}
            {state === "dispatched"
              ? "waiting for the machine to confirm."
              : ""}
          </span>
        </div>
      );
    }
    if (state === "failed" || state === "abandoned") {
      return (
        <div
          className="launch-failed-banner"
          role="alert"
          data-testid="launch-failed-banner"
        >
          <strong>Launch failed</strong>
          <span>
            {launchFacts?.error_code ? `${launchFacts.error_code}: ` : ""}
            {launchFacts?.error_message ||
              "The machine did not start this session."}
          </span>
        </div>
      );
    }
    return null;
  })();

  const headerLeft = (
    <div className="session-workspace-header__left">
      <Button
        variant="ghost"
        size="sm"
        onClick={handleBack}
        title="Back to timeline"
        aria-label="Back to timeline"
      >
        &larr;
      </Button>
      <div className="session-workspace-header__title-stack">
        <div className="session-workspace-header__title-row">
          <span className="session-workspace-header__name" title={title}>
            {title}
          </span>
          <SessionGoalPopover
            goal={displaySession.goal}
            checklist={displaySession.checklist}
            sessionId={displaySession.id}
            provider={displaySession.provider}
            nowMs={nowMs}
            turns={goalTurnCount}
            onEndGoal={goalEndAction ?? undefined}
          />
        </div>
        {identityLabel || gitContextLabel || permissionModeLabel || hasUsageTrigger ? (
          <div
            className="session-workspace-header__identity"
            data-testid="session-identity"
            title={[identityLabel, gitContextLabel, permissionModeLabel].filter(Boolean).join(" · ")}
          >
            <div className="session-workspace-header__meta-line">
              {coreMetaItems.length > 0 ? (
                <span className="session-workspace-header__lead-group">
                  {displaySession.provider ? (
                    <ProviderGlyph
                      provider={displaySession.provider}
                      size={13}
                      variant="bare"
                      className="session-workspace-header__provider-glyph"
                    />
                  ) : null}
                  <span>{coreMetaItems.join(" · ")}</span>
                </span>
              ) : displaySession.provider ? (
                <ProviderGlyph
                  provider={displaySession.provider}
                  size={13}
                  variant="bare"
                  className="session-workspace-header__provider-glyph"
                />
              ) : null}
              {showHeaderModel ? (
                <span className="session-workspace-header__model" data-testid="session-header-model">
                  {coreMetaItems.length > 0 ? " · " : ""}
                  {primaryModelLabel}
                  {upstreamRouteLabel ? (
                    <>
                      {" "}
                      <RoutePill route={upstreamRouteLabel} compact />
                    </>
                  ) : null}
                  {effortLabel && primaryModelLabel ? ` · ${effortLabel}` : ""}
                </span>
              ) : null}
              {gitContextLabel ? (
                <span className="session-workspace-header__git" data-testid="session-git-context">
                  {coreMetaItems.length > 0 || showHeaderModel ? " · " : ""}
                  {gitContextLabel}
                </span>
              ) : null}
              {permissionModeLabel ? (
                <>
                  {" · "}
                  <span
                    className={`session-permission-pill${
                      permissionModeRaw === "bypassPermissions" ? " session-permission-pill--bypass" : ""
                    }`}
                    data-testid="session-permission-mode"
                  >
                    {permissionModeRaw === "bypassPermissions" ? (
                      <>bypass<span className="session-permission-detail"> permissions</span></>
                    ) : permissionModeLabel}
                  </span>
                </>
              ) : null}
              {highRateLimits.map((limit) => (
                <span
                  key={limit.kind}
                  className="session-permission-pill session-rate-limit-pill"
                  data-testid="session-hud-rate-limit"
                  title={limit.resets_at ? `Resets ${limit.resets_at}` : undefined}
                >
                  ⚠ {limit.kind} {Math.round(limit.percent_used ?? 0)}%
                </span>
              ))}
              {hasUsageTrigger ? (
                <>
                  {hasPrecedingHeaderMeta ? " · " : null}
                  <details className="session-hud-usage-popover">
                    <summary className="session-hud-usage-trigger">
                      <span className="session-workspace-header__usage" data-testid="session-usage">
                        {contextFraction != null ? (
                          <span
                            className="session-context-ring"
                            data-testid="session-context-ring"
                            style={{ ["--ring-fill" as string]: `${Math.round(contextFraction * 100)}%` }}
                            title={`${Math.round(contextFraction * 100)}% of the context window`}
                            aria-hidden="true"
                          />
                        ) : null}
                        <span>{usageTriggerLabel}</span>
                      </span>
                      {costLabel ? (
                        <span className="session-workspace-header__cost" data-testid="session-cost">
                          {` · ${costLabel}`}
                        </span>
                      ) : null}
                      {cumulativeDurationLabel ? (
                        <span
                          className="session-workspace-header__duration"
                          data-testid="session-header-duration"
                        >
                          {` · ${cumulativeDurationLabel}`}
                        </span>
                      ) : null}
                    </summary>
                  {hasPopoverDetails ? (
                    <div className="session-hud-usage-panel" data-testid="session-hud-usage-panel">
                      {costLabel ? (
                        <div className="session-hud-usage-row"><span>Cost</span><span>{costLabel}</span></div>
                      ) : null}
                      {highRateLimits.map((limit) => (
                        <div className="session-hud-usage-row" key={limit.kind}>
                          <span>{limit.kind}</span><span>{Math.round(limit.percent_used ?? 0)}%</span>
                        </div>
                      ))}
                      {totalMessages > 0 || totalToolCalls > 0 ? (
                        <div className="session-hud-usage-row">
                          <span>Activity</span>
                          <span>
                            {[
                              totalMessages > 0 ? `${totalMessages} ${totalMessages === 1 ? "msg" : "msgs"}` : null,
                              totalToolCalls > 0 ? `${totalToolCalls} ${totalToolCalls === 1 ? "tool" : "tools"}` : null,
                            ]
                              .filter(Boolean)
                              .join(" · ")}
                          </span>
                        </div>
                      ) : null}
                      {secondaryUsageLabel ? (
                        <div className="session-hud-usage-row">
                          <span>Tokens</span>
                          <span>{secondaryUsageLabel}</span>
                        </div>
                      ) : null}
                      {compactionThreshold != null && compactionThreshold > 0 ? (
                        <div className="session-hud-usage-row" data-testid="session-compaction-threshold">
                          <span>Auto-compact</span>
                          <span>
                            {compactionPercent != null
                              ? `${compactionPercent}% of ${formatCompactTokens(compactionThreshold)}`
                              : formatCompactTokens(compactionThreshold)}
                          </span>
                        </div>
                      ) : null}
                      {cumulativeDurationLabel ? (
                        <div className="session-hud-usage-row">
                          <span>Session time</span>
                          <span
                            className="session-workspace-header__duration"
                            data-testid="session-cumulative-duration"
                          >
                            {cumulativeDurationLabel}
                          </span>
                        </div>
                      ) : null}
                      {editedFilesSummary.fileCount > 0 ? (
                        <div
                          className="session-hud-usage-row"
                          title={editedFilesSummary.fileNames.join(", ")}
                        >
                          <span>Files</span>
                          <span>{editedFilesSummary.label}</span>
                        </div>
                      ) : null}
                      {sessionCronCount > 0 ? (
                        <div className="session-hud-usage-row">
                          <span>Schedules</span>
                          <button
                            type="button"
                            className="session-permission-pill session-cron-pill"
                            data-testid="session-crons-pill"
                            title="View scheduled session crons"
                            onClick={() => setDrawerOpen(true)}
                          >
                            {sessionCronCount} {sessionCronCount === 1 ? "cron" : "crons"}
                          </button>
                        </div>
                      ) : null}
                    </div>
                  ) : null}
                </details>
                </>
              ) : (
                metaItems.slice(coreMetaItems.length).length > 0 ? (
                  <span className="session-workspace-header__counts">
                    {" · "}
                    {metaItems.slice(coreMetaItems.length).join(" · ")}
                  </span>
                ) : null
              )}
              {hasPrecedingHeaderMeta || hasUsageTrigger ? " · " : null}
              <DetailsSwitch />
            </div>
          </div>
        ) : null}
        {continuedToHeadSessionId ? (
          <button
            type="button"
            className="session-branched-from"
            data-testid="session-continued-to-head"
            onClick={() => navigateToSession(continuedToHeadSessionId, { replace: true })}
            title="Open the latest continuation of this thread"
          >
            Continued in latest session →
          </button>
        ) : null}
      </div>
    </div>
  );

  const headerRight = (
    <div className="session-workspace-header__actions">
      <DisplaySettingsPopover
        settings={display.settings}
        onChange={display.update}
        onReplace={display.replace}
      />
      <button
        type="button"
        className={`timeline-pane__filter-toggle${readoutsOpen ? " is-active" : ""}`}
        onClick={() => setReadoutsOpen((open) => !open)}
        aria-label={readoutsOpen ? "Hide readouts" : "Show readouts"}
        aria-pressed={readoutsOpen}
        title="Turn clock, context and activity"
        data-testid="session-readouts-toggle"
      >
        <GaugeIcon width={14} height={14} />
      </button>
      {isConsoleOpen ? (
        <Button
          variant="ghost"
          size="sm"
          disabled={markingDone || consoleBusyReason != null}
          title={consoleBusyReason ?? "Mark Done and move to History"}
          data-testid="session-done-button"
          onClick={() => void handleMarkDone()}
        >
          {markingDone ? "Closing…" : "Done"}
        </Button>
      ) : null}
      <SessionOverflowMenu
        label="Session actions"
        testId="session-overflow-menu"
        items={[
          {
            key: "details",
            label: "Session details",
            testId: "session-info-button",
            opensDialog: true,
            onSelect: () => setDrawerOpen(true),
          },
          ...(resumeAvailable
            ? [
                {
                  key: "resume",
                  label: resumeLoading ? "Checking…" : "Show resume command",
                  disabled: resumeLoading,
                  testId: "session-resume-menu-item",
                  opensDialog: true,
                  onSelect: () => {
                    void handleResume();
                  },
                },
              ]
            : []),
          ...(branchAvailable
            ? [
                {
                  key: "branch",
                  label: "Branch conversation",
                  testId: "session-branch-menu-item",
                  opensDialog: true,
                  onSelect: () => setBranchModalOpen(true),
                },
              ]
            : []),
          ...(isConsoleSession && !isConsoleOpen && session.session_state.disposition.state !== "closed"
            ? [
                {
                  key: "reopen",
                  label: markingDone ? "Moving…" : "Move back to Open",
                  disabled: markingDone,
                  testId: "session-reopen-button",
                  onSelect: () => void handleReopenSession(),
                },
              ]
            : []),
          {
            key: "visibility",
            label: hidingSession
              ? "Saving…"
              : session.user_hidden_from_timeline
                ? "Restore to timeline"
                : "Hide from timeline",
            disabled: hidingSession,
            testId: "session-visibility-button",
            onSelect: () => void handleTimelineVisibility(),
          },
          {
            key: "delete",
            label: deletingSession ? "Deleting…" : "Delete session…",
            disabled: deletingSession,
            danger: true,
            opensDialog: true,
            testId: "session-delete-menu-item",
            onSelect: () => void handleDeleteSession(),
          },
        ]}
      />
    </div>
  );

  const handlePauseRequestResponse = async (
    body: PauseRequestResponseRequest,
  ) => {
    if (!activePauseRequest) return;
    if (config.demoMode) {
      throw new Error(DEMO_READ_ONLY_MESSAGE);
    }
    let result: Awaited<ReturnType<typeof respondToPauseRequest>>;
    try {
      result = await respondToPauseRequest(
        branchSourceSession.id,
        activePauseRequest.id,
        body,
      );
    } finally {
      // A refused answer usually means the request was already answered in
      // the terminal or expired. Refresh either way, as iOS does, so a dead
      // card leaves instead of staying answerable beside its error.
      refreshSessionQueries(branchSourceSession.id);
    }
    toast.success(
      result.status === "rejected" ? "Question cancelled" : "Answer sent",
    );
  };

  return (
    <DetailsModeProvider>
    <div
      className={workspaceClassName}
      style={displayStyle}
      data-session-id={displaySession.id}
      data-state-commit-seq={
        displaySession.session_state.commit_seq ?? undefined
      }
      data-activity-state={displaySession.session_state.activity.state}
      data-activity-observed-at={
        displaySession.session_state.activity.observed_at ?? undefined
      }
      data-control-path={
        interaction.isManagedLocalSession ? "managed" : "unmanaged"
      }
      data-runtime-tone={runtime.tone}
    >
      {launchPendingBanner}
      <div className="session-workspace-body">
        <div className="session-workspace-shell">
          <TimelinePane
            readingKey={highlightEventId == null ? sessionId : null}
            items={items}
            continueSessionId={composerDisabledReason ? null : sessionChatTarget.id}
            subagents={subagents}
            provider={displaySession.provider}
            outbox={outboxEntries}
            liveness={{ facts: displaySession.session_state, host: identityHost }}
            topBanner={
              branchedFromSessionId ||
              Boolean(displaySession.sync_warning) ||
              showAttentionBanner ||
              primaryModelLabel ||
              gitContextLabel ||
              permissionModeLabel ||
              contextPercentLabel ||
              costLabel ||
              showAwayRecap ? (
                <div className="session-top-stack">
                  {branchedFromSessionId ? (
                    <div className="session-source">
                      <span>
                        {isContinuation ? "Continued" : "Forked"} from {parentAgent ? getProviderLabel(parentAgent) : "an earlier session"}
                      </span>
                      <button
                        type="button"
                        data-testid="session-branched-from"
                        onClick={() => navigateToSession(branchedFromSessionId)}
                      >
                        View original
                      </button>
                    </div>
                  ) : null}
                  {displaySession.sync_warning ? (
                    <div
                      className="session-attention-banner"
                      role="alert"
                      data-testid="session-sync-warning-banner"
                    >
                      <div className="session-attention-banner__copy">
                        <span className="session-attention-banner__badge">
                          {displaySession.sync_warning.status === "broken" ? "Sync broken" : "Sync stalled"}
                        </span>
                        <span className="session-attention-banner__text">
                          {displaySession.sync_warning.detail
                            ? `${displaySession.sync_warning.headline}: ${displaySession.sync_warning.detail}`
                            : displaySession.sync_warning.headline}
                        </span>
                      </div>
                    </div>
                  ) : null}
                  {showAttentionBanner ? (
                    <div
                      className="session-attention-banner"
                      data-testid="session-needs-attention-banner"
                    >
                      <div className="session-attention-banner__copy">
                        <span className="session-attention-banner__badge">Needs you</span>
                        <span className="session-attention-banner__text">
                          {activePauseRequest?.title?.trim() ||
                            activePauseRequest?.summary?.trim() ||
                            displaySession.session_state.presentation.primary?.label ||
                            "Waiting for your response"}
                        </span>
                      </div>
                      <button
                        type="button"
                        className="session-attention-banner__action"
                        onClick={() => {
                          timelineList?.scrollTo({
                            top: timelineList.scrollHeight,
                            behavior: "smooth",
                          });
                        }}
                      >
                        Respond ↓
                      </button>
                    </div>
                  ) : null}
                {primaryModelLabel ||
                gitContextLabel ||
                permissionModeLabel ||
                contextPercentLabel ||
                costLabel ? (
                  <div className="session-mobile-hud" data-testid="session-mobile-hud">
                    <div className="session-mobile-hud__track">
                      {primaryModelLabel ? (
                        <span className="session-mobile-hud__item">
                          {primaryModelLabel}
                          {upstreamRouteLabel ? (
                            <>
                              {" "}
                              <RoutePill route={upstreamRouteLabel} compact />
                            </>
                          ) : null}
                          {effortLabel ? ` · ${effortLabel}` : ""}
                        </span>
                      ) : null}
                      {worktreeName || gitBranch ? (
                        <span className="session-mobile-hud__item">
                          {worktreeName ? `wt:${worktreeName}` : `git:${gitBranch}`}
                        </span>
                      ) : null}
                      {permissionModeLabel ? (
                        <span
                          className={`session-permission-pill${
                            permissionModeRaw === "bypassPermissions"
                              ? " session-permission-pill--bypass"
                              : ""
                          }`}
                        >
                          {permissionModeLabel}
                        </span>
                      ) : null}
                      {contextPercentLabel || costLabel ? (
                        <span className="session-mobile-hud__item session-mobile-hud__usage">
                          {contextFraction != null ? (
                            <span
                              className="session-context-ring"
                              style={{
                                ["--ring-fill" as string]: `${Math.round(contextFraction * 100)}%`,
                              }}
                              aria-hidden="true"
                            />
                          ) : null}
                          {[contextPercentLabel, costLabel].filter(Boolean).join(" · ")}
                        </span>
                      ) : null}
                      {highRateLimits.map((limit) => (
                        <span
                          key={limit.kind}
                          className="session-permission-pill session-rate-limit-pill"
                        >
                          ⚠ {limit.kind} {Math.round(limit.percent_used ?? 0)}%
                        </span>
                      ))}
                    </div>
                  </div>
                ) : null}
                {showAwayRecap && displaySession.recap?.text ? (
                  <div
                    className={`session-away-recap${recapExpanded ? " is-expanded" : ""}`}
                    data-testid="session-away-recap"
                  >
                    <span className="session-away-recap__label">Since you left</span>
                    <span
                      className="session-away-recap__text"
                      title={recapExpanded ? undefined : displaySession.recap.text}
                    >
                      {displaySession.recap.text}
                    </span>
                    {displaySession.recap.text.length > 90 ? (
                      <button
                        type="button"
                        className="session-away-recap__action session-away-recap__more"
                        aria-expanded={recapExpanded}
                        onClick={() => setRecapExpanded((open) => !open)}
                      >
                        {recapExpanded ? "Less" : "More"}
                      </button>
                    ) : null}
                    <button
                      type="button"
                      className="session-away-recap__action"
                      onClick={() => {
                        timelineList?.scrollTo({
                          top: timelineList.scrollHeight,
                          behavior: "smooth",
                        });
                      }}
                    >
                      Jump ↓
                    </button>
                    <button
                      type="button"
                      className="session-away-recap__dismiss"
                      aria-label="Dismiss recap"
                      title="Dismiss"
                      data-testid="session-away-recap-dismiss"
                      onClick={() => setRecapDismissedKey(recapKey)}
                    >
                      ×
                    </button>
                  </div>
                ) : null}
              </div>
            ) : null
          }
          totalEntries={totalEntries}
          loadedEntries={loadedEntryCount}
          abandonedEvents={abandonedEvents}
          showAbandonedBranches={showAbandonedBranches}
          onShowAbandonedBranchesChange={setShowAbandonedBranches}
          hasPreviousPage={hasPreviousPage ?? false}
          isFetchingPreviousPage={isFetchingPreviousPage}
          onFetchPreviousPage={() => void fetchPreviousPage()}
          loading={eventsLoading}
          error={eventsError}
          controlOnly={controlOnly}
          selectedKey={selectedKey}
          onSelectKey={selectKey}
          onVisibleSelectionChange={handleVisibleSelectionChange}
          headerLeft={headerLeft}
          headerTarget={headerSlot}
          headerState={
            showHeaderState ? (
              <SessionStateBadge
                tone={headerState.tone}
                text={headerState.text}
                ended={displaySession.session_state.disposition.state === "closed"}
                testId="session-header-state"
              />
            ) : null
          }
          headerRight={headerRight}
          outline={pinnedTurnOutline}
          turnOverlay={floatingTurnTicks}
          rail={
            readoutsOpen ? (
            <ReadoutRail
              activity={<Sparkline data={headerActivityBuckets} live={turnLive} />}
              turnSeconds={turnSeconds}
              turnLive={turnLive}
              contextTokens={displaySession.usage_latest?.context_tokens ?? null}
              contextWindow={displaySession.usage_latest?.context_window ?? null}
              toolCallsThisTurn={toolCallsThisTurn}
              toolCallsLive={turnLive}
              waitingOn={turnLive ? waitingOn : null}
            />
            ) : null
          }
          listRef={attachTimelineList}
          dock={
            <div
              className="session-control-dock session-control-dock--bar"
              data-testid="session-control-dock"
            >
              <div
                className="session-balanced-field"
                data-testid="session-balanced-field"
              >
                <div className="session-control-dock__composer">
                  {activePauseRequest ? (
                    <SessionPauseRequestPanel
                      pauseRequest={activePauseRequest}
                      onRespond={handlePauseRequestResponse}
                    />
                  ) : null}
                  <SessionChat
                    key={sessionChatTarget.id}
                    session={sessionChatTarget}
                    liveActivity={workspace.liveActivity}
                    chatMode={
                      interaction.mode === "managed_local"
                        ? "managed_local"
                        : undefined
                    }
                    composerPlaceholder={interaction.placeholder}
                    composerDisabledReason={composerDisabledReason}
                    composerDisabledTitle={
                      activePauseRequest
                        ? "Response required"
                        : resumeAvailable
                          ? "Run ended"
                          : interaction.notice?.title ?? null
                    }
                    composerDisabledAction={
                      resumeAvailable || showBranchCard ? (
                        <>
                          {/* A strip, not a form: the prompt for a branch
                              opens in a sheet, so an ended session keeps its
                              transcript on screen, phone included. */}
                          {showBranchCard && branchAvailable ? (
                            <Button
                              type="button"
                              variant="primary"
                              size="sm"
                              onClick={() => setBranchModalOpen(true)}
                              aria-haspopup="dialog"
                              title={`Start a new ${interaction.providerLabel} session on ${runtimeHostLabel} that continues this conversation`}
                              data-testid="session-branch-open"
                            >
                              Continue here
                            </Button>
                          ) : null}
                          {resumeAvailable ? (
                            <Button
                              type="button"
                              variant={showBranchCard && branchAvailable ? "secondary" : "primary"}
                              size="sm"
                              onClick={() => void handleResume()}
                              disabled={resumeLoading}
                              aria-haspopup="dialog"
                              data-testid="session-resume-button"
                            >
                              {resumeLoading ? "Checking…" : "Show resume command"}
                            </Button>
                          ) : null}
                          {showBranchCard && !branchAvailable ? (
                            <BranchSessionCard
                              sessionId={branchSourceSession.id}
                              providerLabel={interaction.providerLabel}
                              machineLabel={runtimeHostLabel}
                              available={false}
                              unavailableReason={branchAction?.reason}
                              onBranched={navigateToSession}
                            />
                          ) : null}
                        </>
                      ) : null
                    }
                    managedLaunchSuggestion={null}
                    submitLabel={interaction.submitLabel}
                    canFollowUp={Boolean(
                      displaySession.capabilities?.can_follow_up,
                    )}
                    canSteerActiveTurn={Boolean(
                      displaySession.capabilities?.can_steer_active_turn,
                    )}
                    timelineItems={items}
                    activityFeed={activityFeed ?? null}
                    onOutboxChange={setOutboxEntries}
                    streamConnected={streamConnected}
                    onOpenResume={resumeAvailable ? () => void handleResume() : undefined}
                    onOpenBranch={branchAvailable ? () => setBranchModalOpen(true) : undefined}
                    continuationTargets={continuationTargets}
                    onContinued={(childSessionId) => navigateToSession(childSessionId, { replace: true })}
                    onGoalEndActionChange={handleGoalEndActionChange}
                    composerHeaderAccessory={
                      <SessionRuntimeStrip
                        session={displaySession}
                        interaction={interaction}
                        testId="session-control-strip"
                        activityFeed={activityFeed ?? null}
                        streamConnected={streamConnected}
                        compact
                      />
                    }
                  />
                </div>
              </div>
            </div>
          }
        />
        {debugTelemetry ? (
          <div className="session-workspace-debug">
            <RenderTelemetryPanel sessionId={session.id} />
          </div>
        ) : null}
        </div>
      </div>
      <SessionInfoDrawer
        open={drawerOpen}
        onClose={() => setDrawerOpen(false)}
        title={title}
      >
        <SessionContextPane
          session={displaySession}
          title={title}
          headThreadSession={headThreadSession}
          threadSessions={threadSessions}
          isViewingHead={isViewingHead}
          onOpenSession={(nextId) => {
            setDrawerOpen(false);
            navigateToSession(nextId);
          }}
          onOpenLatest={() => {
            if (!headThreadSession) return;
            setDrawerOpen(false);
            navigateToSession(headThreadSession.id);
          }}
          continuationNotice={interaction.notice}
          hideHero
        />
      </SessionInfoDrawer>
      {resumeIntent ? (
        <ResumeSessionModal
          intent={resumeIntent}
          unexpectedStop={isUnexpectedResumeStop(
            displaySession.session_state.run?.end_reason ??
              displaySession.runtime_display?.terminal_reason ??
              displaySession.session_state.disposition.close_reason,
          )}
          onClose={() => setResumeIntent(null)}
        />
      ) : null}
      {branchModalOpen && branchAvailable ? (
        <div
          className="session-branch-modal-backdrop"
          role="dialog"
          aria-modal="true"
          aria-label="Pick up where this left off"
          data-testid="session-branch-modal"
          onClick={() => setBranchModalOpen(false)}
        >
          <div
            className="session-branch-modal"
            onClick={(event) => event.stopPropagation()}
          >
            <div className="session-branch-modal__top">
              <h3>Pick up where this left off</h3>
              <Button
                type="button"
                variant="ghost"
                size="sm"
                onClick={() => setBranchModalOpen(false)}
              >
                Close
              </Button>
            </div>
            <BranchSessionCard
              sessionId={branchSourceSession.id}
              providerLabel={interaction.providerLabel}
              machineLabel={runtimeHostLabel}
              available={branchAvailable}
              unavailableReason={branchAction?.reason}
              onBranched={(branchSessionId) => {
                setBranchModalOpen(false);
                navigateToSession(branchSessionId);
              }}
            />
          </div>
        </div>
      ) : null}
    </div>
    </DetailsModeProvider>
  );
}

export default function SessionDetailPage() {
  const { sessionId } = useParams<{ sessionId: string }>();
  const location = useLocation();
  const [searchParams] = useSearchParams();

  const highlightEventId = useMemo(() => {
    const raw = searchParams.get("event_id");
    return raw || null;
  }, [searchParams]);

  const debugTelemetry = searchParams.get("debug") === "telemetry";
  const shouldAutoResume = searchParams.get("resume") === "1";
  const returnTo =
    (location.state as { from?: string } | null)?.from ?? "/timeline";

  if (shouldAutoResume) {
    const next = new URLSearchParams(searchParams);
    next.delete("resume");
    return (
      <Navigate
        to={{
          pathname: location.pathname,
          search: next.toString() ? `?${next.toString()}` : "",
        }}
        replace
        state={{ from: returnTo }}
      />
    );
  }

  // Key the workspace by session ID so filters, selection, and scroll state reset
  // through remount semantics instead of a session-sync effect inside the hook.
  // The rail around it comes from SessionRailLayout, which stays mounted.
  return (
    <SessionDetailWorkspaceRoute
      key={sessionId ?? "__missing-session__"}
      sessionId={sessionId ?? null}
      highlightEventId={highlightEventId}
      returnTo={returnTo}
      debugTelemetry={debugTelemetry}
    />
  );
}
