import { useLayoutEffect, useMemo, useRef, type ReactNode } from "react";
import type { TimelineItem } from "@/shared/session/model";
import {
  formatTurnDuration,
  getInteractionDisplayInfo,
  getToolIntentLabel,
  getToolSummary,
  isToolIntentAuthored,
  isToolInteractionRunning,
} from "@/shared/session/model";
import { isSessionClosed, sessionHasFailedRun } from "@/shared/session/sessionRuntime";
import { StatusBulb } from "@/shared/instruments/StatusLamp";
import {
  getRunningTurnStartMs,
  servedRunningCall,
  servedRunningCallCount,
} from "@/shared/instruments/toolActivity";
import { BEAT_MS } from "@/shared/hooks/useHeartbeat";
import { getWindowActivity } from "@/shared/hooks/useWindowActivity";
import { delegatedWorkLabel, headlineIsLastObservedBackground, mainLoopStatusLabel } from "@/shared/session/sessionStatus";
import {
  formatClockTime,
  getSessionHeaderState,
} from "../sessionHeaderState";
import type { SessionActivityFeed } from "../sessionActivityFeed";
import { BackgroundWorkLine, longestRunningWork } from "../BackgroundTaskRoster";
import { LiveLine, type LiveActivity } from "./LiveLine";
import type { SessionChatTarget } from "./SessionChat";

export function useComposerLeafPulse(
  activityFeed: SessionActivityFeed | null,
  leafLive: boolean,
) {
  const leafRef = useRef<HTMLSpanElement | null>(null);
  const leafAnimationRef = useRef<Animation | null>(null);

  useLayoutEffect(() => {
    const node = leafRef.current;
    if (!node) return;
    leafAnimationRef.current?.cancel();
    leafAnimationRef.current = null;
    if (!leafLive) {
      node.style.opacity = "0";
      node.style.boxShadow = "none";
      return;
    }
    const reduceMotion =
      typeof window.matchMedia === "function" &&
      window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    if (reduceMotion) {
      node.style.opacity = "0.75";
      node.style.boxShadow = "0 0 8px rgba(240, 138, 36, 0.45)";
      return;
    }
    node.style.opacity = "0.22";
    // Static glow stays off the main-thread repaint path; WAAPI animates opacity only.
    node.style.boxShadow = "0 0 10px 1px rgba(240, 138, 36, 0.55)";
    // One flash per beat at most, never restarted: a provider that streams
    // reply text sends a frame every 50-200 ms, and a flash per frame strobed.
    let lastFlashAt = Number.NEGATIVE_INFINITY;
    const unsubscribe = activityFeed?.subscribe((frame) => {
      if (!frame || frame.kind === "state") return;
      if (getWindowActivity() !== "focused") return;
      if (typeof node.animate !== "function") return;
      const now = performance.now();
      if (now - lastFlashAt < BEAT_MS) return;
      lastFlashAt = now;
      leafAnimationRef.current = node.animate(
        [
          { opacity: 0.22 },
          { opacity: 1, offset: 0.14 },
          { opacity: 0.22 },
        ],
        {
          duration: 550,
          easing: "cubic-bezier(0.2, 0.8, 0.2, 1)",
        },
      );
    });
    return () => {
      unsubscribe?.();
      leafAnimationRef.current?.cancel();
      leafAnimationRef.current = null;
    };
  }, [activityFeed, leafLive]);

  return leafRef;
}

export function useComposerStatusState({
  session,
  activityNowMs,
  timelineItems,
  liveActivity,
  composerPlaceholder,
}: {
  session: SessionChatTarget;
  activityNowMs: number;
  timelineItems?: TimelineItem[];
  liveActivity?: LiveActivity | null;
  composerPlaceholder?: string;
}) {
  const activity = session.session_state.activity;
  // Composer status line: ember + the server's working label + a mono timer
  // while a turn is active, ember + the server's attention copy when a
  // provider question is pending; at rest on an open session it folds into
  // the placeholder (a closed one keeps the caller's). Shares its
  // tone read with the session header (sessionHeaderState.ts) so the two
  // never disagree about live/attention/cool, but keeps its own mono clock
  // timer rather than a word-based duration, matching the instrument
  // panel's Nixie-style readout (Phase 4 wraps it in a capsule).
  //
  // `turnStartMs` is the same shared turn-elapsed anchor the session header
  // and the readout rail use (getRunningTurnStartMs): the server's turn
  // start, so this clock can never drift from theirs or the phone's.
  const turnStartMs = useMemo(
    () => getRunningTurnStartMs(session.session_state, timelineItems ?? []),
    [session.session_state, timelineItems],
  );
  const composerState = getSessionHeaderState(
    session,
    activityNowMs,
    turnStartMs,
  );
  const isDelegatedWork =
    composerState.tone === "live" &&
    delegatedWorkLabel(session.session_state, activityNowMs) !== null;

  // The newest saved call still running, unless the model spoke after it.
  const runningRow = useMemo(() => {
    for (let index = (timelineItems?.length ?? 0) - 1; index >= 0; index -= 1) {
      const item = timelineItems![index];
      if (item.kind === "message" || item.kind === "reasoning") return null;
      if (item.kind === "tool" && isToolInteractionRunning(item.interaction)) {
        const said = getToolIntentLabel(item.interaction) ?? getToolSummary(item.interaction);
        return {
          text: isToolIntentAuthored(item.interaction)
            ? said
            : `${getInteractionDisplayInfo(item.interaction).displayName} ${said}`,
          at: item.interaction.timestamp,
        };
      }
    }
    return null;
  }, [timelineItems]);

  // The stream shows a call or a thought before the state read says so.
  const streamAheadAt = Math.max(
    Date.parse(liveActivity?.thinkingAt ?? "") || 0,
    Date.parse(runningRow?.at ?? "") || 0,
    liveActivity?.call?.tool_call_state === "running" ? Date.parse(liveActivity.call.timestamp ?? "") || 0 : 0,
  );
  const streamAhead =
    composerState.tone === "cool" &&
    !isSessionClosed(session) &&
    !sessionHasFailedRun(session) &&
    streamAheadAt > (Date.parse(activity.observed_at ?? "") || 0);
  const composerElapsedSeconds =
    composerState.tone === "live" && !isDelegatedWork && turnStartMs != null
      ? Math.max(0, Math.floor((activityNowMs - turnStartMs) / 1_000))
      : null;
  // The server's label, verbatim, exactly as the session header shows it. It
  // only renders while the header's freshness gate calls the session live.
  const composerWorkingLabel = mainLoopStatusLabel(session.session_state);
  // The server counts the turn's running calls and names the lead one, so
  // the line reads the same here as on the phone. They are transcript
  // evidence, so they speak only while the activity axis says a tool runs.
  const executing = session.session_state?.activity?.state === "executing";
  const runningCall = servedRunningCall(session.session_state);
  const runningCallCount = servedRunningCallCount(session.session_state);
  const composerForegroundDetail =
    composerState.tone === "live" && executing && runningCallCount === 1 && runningCall?.hasHeadline
      ? runningCall.label
      : null;
  // The line leads with what is happening in the transcript's own words: the
  // running call's headline when one is running ("Run the driving unit
  // tests"), "Thinking" if the stream moved ahead of a resting state read, or
  // the server's label otherwise (which already reads "3 calls running" when
  // several run at once).
  const composerLeadLabel = composerForegroundDetail || (streamAhead ? "Thinking" : composerWorkingLabel);
  const leafLive = composerState.tone === "live" && !isDelegatedWork;
  // The time of what the headline describes, which is the activity's only when
  // the headline is about the main loop.
  const composerObservedClock = formatClockTime(
    Date.parse(session.session_state.presentation.primary?.observed_at ?? activity.observed_at ?? ""),
  );
  // Only an open, resting session continues from here; an ended one that
  // still accepts input keeps the caller's own placeholder.
  const dockPlaceholder =
    composerState.tone === "cool" && !isSessionClosed(session) && session.session_state.mode !== "shadow"
      ? "Message to continue"
      : composerPlaceholder || "Message";

  return {
    composerState,
    isDelegatedWork,
    executing,
    runningRow,
    runningCallCount,
    streamAhead,
    composerElapsedSeconds,
    composerLeadLabel,
    composerObservedClock,
    leafLive,
    dockPlaceholder,
  };
}

interface ComposerStatusLineProps {
  session: SessionChatTarget;
  activityNowMs: number;
  liveActivity?: LiveActivity | null;
  accessoryInToolbar: boolean;
  showComposerUnavailableState: boolean;
  showMachineChip: boolean;
  isMobileComposer: boolean;
  parkedBackgroundWork: boolean;
  isInterrupting: boolean;
  backgroundStopAll?: () => void;
  stopInterruptButton: ReactNode;
  composerHeaderAccessory?: ReactNode;
  composerState: ReturnType<typeof getSessionHeaderState>;
  isDelegatedWork: boolean;
  executing: boolean;
  runningRow: { text: string; at: string } | null;
  runningCallCount: number;
  streamAhead: boolean;
  composerElapsedSeconds: number | null;
  composerLeadLabel: string | null;
  composerObservedClock: string | null;
  /** "Starting OMP on cube": a Console turn is starting its provider for a
   * send the provider does not hold yet. */
  startingLabel?: string | null;
}

export function ComposerStatusLine({
  session,
  activityNowMs,
  liveActivity,
  accessoryInToolbar,
  showComposerUnavailableState,
  showMachineChip,
  isMobileComposer,
  parkedBackgroundWork,
  isInterrupting,
  backgroundStopAll,
  stopInterruptButton,
  composerHeaderAccessory,
  composerState,
  isDelegatedWork,
  executing,
  runningRow,
  runningCallCount,
  streamAhead,
  composerElapsedSeconds,
  composerLeadLabel,
  composerObservedClock,
  startingLabel = null,
}: ComposerStatusLineProps) {
  // The status strip above the composer: live state only, outside the
  // composer's border, because nothing in it edits the next message. One line
  // per source, each only when it has something to say: NEEDS YOU, then NOW
  // (the main agent itself), with background work folded into its right side.
  // It is the page's one status sentence: the header carries none, so NOW
  // also speaks when the composer itself is unavailable (an observed session).
  // Durable intent (goal, plan) lives in the header, not here.
  // A headline that is only the last background report is the background
  // trigger's to say, with its age; saying it here too repeats it.
  const unknownIsBackgroundReport =
    composerState.tone === "unknown" && headlineIsLastObservedBackground(session.session_state);
  const waitingOnWork = isDelegatedWork && session.session_state?.delegation?.blocks_parent;
  const showNowLine =
    (composerState.tone === "live" && (!isDelegatedWork || waitingOnWork)) ||
    (!showComposerUnavailableState && streamAhead) ||
    (composerState.tone === "unknown" && !unknownIsBackgroundReport);
  // Waiting on background work, the headline already counts it ("Waiting on 2
  // commands · 1 task"); the line adds how long the oldest piece has run, and
  // the background trigger keeps only Show and what the headline lacks.
  const waitingLongest =
    waitingOnWork && !isMobileComposer ? longestRunningWork(session.session_state?.delegation, activityNowMs) : null;
  const backgroundInNowLine = Boolean(waitingOnWork) || !isMobileComposer;
  const showAttentionLine = !showComposerUnavailableState && composerState.tone === "attention";
  // At rest the line names the resting state ("Idle since 9:21", "Run
  // failed") unless the machine chip already speaks for the session; delegated
  // work at rest is the BACKGROUND line's to say.
  const hasDelegatedWork =
    session.session_state?.delegation?.state === "pending" &&
    ((session.session_state.delegation.count ?? 0) > 0 || (session.session_state.delegation.items?.length ?? 0) > 0);
  // The agent's side while its provider starts: the send's own mark stays a
  // single tick until the provider holds it, so this line is the only motion.
  const showStartingLine =
    !showComposerUnavailableState && !showNowLine && !showAttentionLine && Boolean(startingLabel);
  const showRestLine =
    !showComposerUnavailableState &&
    !showNowLine &&
    !showStartingLine &&
    composerState.tone === "cool" &&
    !showMachineChip &&
    !hasDelegatedWork &&
    Boolean(composerState.text);

  return (
    <div className="session-status-strip" data-testid="session-status-strip">
      {showAttentionLine ? (
        <div className="status-strip-line status-strip-line--attention" data-testid="session-status-needs-you">
          <span className="status-strip-line__label">Needs you</span>
          <StatusBulb state="waiting" />
          <span className="status-strip-line__text" title={composerState.text}>
            {composerState.text}
          </span>
        </div>
      ) : null}
      {showNowLine ? (
        <div className="status-strip-line" data-testid="session-status-now">
          <span className="status-strip-line__label">Now</span>
          <div className="session-chat-composer__head" data-testid="session-chat-composer-head">
            {waitingOnWork ? (
              <>
                <StatusBulb state="waiting" />
                <span className="session-chat-composer__head-label" title={composerLeadLabel ?? undefined}>
                  {composerLeadLabel}
                </span>
                {waitingLongest ? (
                  <span
                    className="session-chat-composer__longest"
                    title="How long the oldest background piece has run"
                    data-testid="session-status-now-longest"
                  >
                    longest {waitingLongest}
                  </span>
                ) : null}
              </>
            ) : composerState.tone === "unknown" ? (
              <>
                <StatusBulb state="unknown" />
                <span className="session-chat-composer__head-label" title={composerState.text}>
                  {composerState.text}
                </span>
                {composerObservedClock ? (
                  <span
                    className="session-chat-composer__head-detail"
                    title={`last observed at ${composerObservedClock}`}
                  >
                    last observed at {composerObservedClock}
                  </span>
                ) : null}
              </>
            ) : (
              <>
                <StatusBulb state="working" />
                <LiveLine
                  label={composerLeadLabel || composerState.text}
                  labelAt={executing ? session.session_state?.turn?.lead_call?.started_at ?? null : null}
                  running={runningCallCount > 1 ? null : runningRow}
                  activity={runningCallCount > 1 ? null : liveActivity}
                />
                {composerElapsedSeconds != null ? (
                  <span
                    className="session-chat-composer__turn-clock"
                    title="Time in this turn"
                    data-testid="session-chat-composer-turn-clock"
                  >
                    turn {formatTurnDuration(composerElapsedSeconds * 1_000)}
                  </span>
                ) : null}
              </>
            )}
          </div>
          {backgroundInNowLine ? (
            <BackgroundWorkLine
              inline
              countsInHeadline={Boolean(waitingOnWork)}
              provider={session.provider}
              delegation={session.session_state?.delegation}
              pendingBackgroundAgentCount={session.pending_background_agent_count}
              nowMs={activityNowMs}
              onStopAll={backgroundStopAll}
              stopping={isInterrupting}
            />
          ) : null}
          {/* At phone width the toolbar has no room: Stop rides beside the
              state it stops. */}
          {isMobileComposer && !parkedBackgroundWork && stopInterruptButton ? (
            <span className="status-strip-line__stop">{stopInterruptButton}</span>
          ) : null}
        </div>
      ) : null}
      {showStartingLine ? (
        <div className="status-strip-line" data-testid="session-status-now" data-now="starting">
          <span className="status-strip-line__label">Now</span>
          <div className="session-chat-composer__head" data-testid="session-chat-composer-head">
            <StatusBulb state="working" />
            <span className="session-chat-composer__head-label" data-testid="session-status-starting">
              {startingLabel}
            </span>
          </div>
          {isMobileComposer && stopInterruptButton ? (
            <span className="status-strip-line__stop">{stopInterruptButton}</span>
          ) : null}
        </div>
      ) : null}
      {showRestLine ? (
        <div className="status-strip-line status-strip-line--rest" data-testid="session-status-now">
          <span className="status-strip-line__label">Now</span>
          <div className="session-chat-composer__head" data-testid="session-chat-composer-head">
            <span className="session-chat-composer__head-detail" title={composerState.text}>
              {composerState.text}
            </span>
          </div>
        </div>
      ) : null}
      {!showNowLine || !backgroundInNowLine ? (
        <BackgroundWorkLine
          provider={session.provider}
          delegation={session.session_state?.delegation}
          pendingBackgroundAgentCount={session.pending_background_agent_count}
          nowMs={activityNowMs}
          onStopAll={backgroundStopAll}
          stopping={isInterrupting}
        />
      ) : null}
      {composerHeaderAccessory && !accessoryInToolbar ? (
        <span className="session-chat-composer__head-accessory">{composerHeaderAccessory}</span>
      ) : null}
    </div>
  );
}
