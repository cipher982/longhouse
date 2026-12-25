/**
 * SessionRow — inbox-style row for a single session thread.
 *
 * Reserved geometry: the right metadata cluster has fixed width and
 * fixed height, so status/time changes never reflow the row. State
 * transitions (idle → thinking → idle) crossfade in place.
 */

import { memo, useCallback, useEffect, useRef, useState, type CSSProperties, type ReactNode, type Ref } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { toast } from "react-hot-toast";
import { setSessionTimelineVisibility } from "@/shared/api/agents";
import { canMarkSessionDone, isOnShelf, isUnread } from "./timelineInboxModel";
import { useMarkSessionDone } from "./useMarkSessionDone";
import type { DraggableAttributes } from "@dnd-kit/core";
import type { SyntheticListenerMap } from "@dnd-kit/core/dist/hooks/utilities";
import { getTimelineSessionAnchor, type SessionStateFacts, type TimelineSessionCard } from "@/shared/api/agents";
import { isSessionClosed, resolveTimelineSignal, timelineSignalLabel, type TimelineSignal } from "@/shared/session/sessionRuntime";
import type { StatusLampState } from "@/shared/instruments/StatusLamp";
import { HearthLamp } from "@/shared/instruments/hearth/Hearth";
import { hearthModeForLamp, hearthSnapshotFromSession } from "@/shared/instruments/hearth/signals";
import { formatRelativeTime } from "@/shared/lib/dateUtils";
import { getBranchLabel, getDriftTitle, getSessionCardText } from "@/shared/session/sessionLabels";
import { ACTIVITY_UNCERTAIN_LABEL, workClaimExpired } from "@/shared/session/sessionStatus";
import { renderHighlightedText } from "./searchHighlight";
import { preloadSessionDetailPage } from "@/app/routeChunks";
import { formatGoalDuration } from "@/shared/session/slashCommands";
import { goalElapsedSeconds } from "@/features/session/SessionGoalPopover";
import { ProviderGlyph } from "@/shared/ui/ProviderGlyph";

const HOVER_PREFETCH_DELAY_MS = 180;

type RowControlTone = "live" | "reattach" | "observe" | "degraded" | "search";

export interface RowControlPresentation {
  label: string;
  tone: RowControlTone;
  title: string;
}

export interface SessionRowProps {
  thread: TimelineSessionCard;
  onClick: () => void;
  onPrefetch?: () => void;
  allowHoverPrefetch?: () => boolean;
  highlightQuery?: string;
  relativeNowMs: number;
  closed?: boolean;
  /** Unread Console result indicator (defaults to server-derived unread on Open rows). */
  unread?: boolean;
  /** Optional custom Done handler (e.g. shared with drag-to-History). */
  onMarkDone?: (thread: TimelineSessionCard) => void;
  /** True when this row is currently being dragged (visual hint). */
  dragging?: boolean;
  /** dnd-kit `setNodeRef`. */
  forwardedRef?: Ref<HTMLDivElement | HTMLButtonElement>;
  /** dnd-kit transform/transition style. */
  style?: CSSProperties;
  /** dnd-kit attributes (role, aria-roledescription, etc). */
  sortableAttributes?: DraggableAttributes;
  /** dnd-kit listeners (pointer/keyboard activators). Spread onto the row. */
  sortableListeners?: SyntheticListenerMap;
}

export const SessionRow = memo(function SessionRow({
  thread,
  onClick,
  onPrefetch,
  allowHoverPrefetch,
  relativeNowMs,
  highlightQuery,
  closed = false,
  unread,
  onMarkDone,
  dragging = false,
  forwardedRef,
  style,
  sortableAttributes,
  sortableListeners,
}: SessionRowProps) {
  const session = thread.head;
  const isClosed = closed || isCardClosed(thread);
  const effectiveUnread = unread ?? (isOnShelf(thread) && isUnread(thread));
  const showDoneButton = canMarkSessionDone(thread);
  const text = getSessionCardText(session, { titleMaxChars: 96, subheadingMaxChars: 200 });
  const branch = getBranchLabel(session.git_branch);
  const provider = session.provider;
  const machine = getMachineLabel(session.device_id);
  const control = getRowControlPresentation(session.session_state);
  // Mode chip (Helm / Console / Shadow, labelled by what you can do here).
  // Distinct from `control`, the finer-grained access capability.
  const modeChip = getModeChip(session.session_state.mode);
  // The chip says what you can do here; the hover sentence says why, plus the
  // one access state that changes that answer (the machine is offline).
  const modeChipTitle = modeChip
    ? control.tone === "degraded" ? `${modeChip.title} ${control.title}.` : modeChip.title
    : null;
  const startedAtIso = session.started_at;
  // Unread rows label by result completion while resting in Open.
  const unreadOutcome = session.session_state.last_result_outcome;
  const unreadOutcomeLabel = unreadOutcome === "failed" ? "Failed" : unreadOutcome === "cancelled" ? "Cancelled" : "Finished";
  const seenAtForTime = effectiveUnread ? (session.session_state.last_result_at ?? null) : getTimelineSessionAnchor(session);
  // Full "Updated 3m ago" / "Failed 40m ago" string — the verb prefix lives
  // in the title/aria-label; the activity column already names the verb, so
  // the visible age cell (an 84px-wide column) shows the bare relative time.
  const timeLabel = getRowTimeLabel({
    seenAt: seenAtForTime,
    seenAtPrefix: effectiveUnread ? unreadOutcomeLabel : "Updated",
    startedAt: startedAtIso,
    relativeNowMs,
  });
  const ageText = getRowAgeText({ seenAt: seenAtForTime, startedAt: startedAtIso, relativeNowMs });

  const { statusTone, statusLabel, signal, lampState } = getRowStatus({
    thread,
    relativeNowMs,
    closed: isClosed,
    unread: effectiveUnread,
  });
  const resting = !isOnShelf(thread, relativeNowMs);
  const hearthMode = resting
    ? (isClosed || signal === "closed" ? "ended" : "idle")
    : hearthModeForLamp(lampState);
  const hearthBase = hearthSnapshotFromSession(session, hearthMode, relativeNowMs);
  const hearthSnapshot = resting ? { ...hearthBase, mode: hearthMode } : hearthBase;

  // When the user is searching and the backend returned a match snippet,
  // show that as the row's secondary line with the query highlighted.
  const matchSnippet = session.match_snippet ?? null;
  const showSnippet = !!highlightQuery && !!matchSnippet;
  // B-lite drift line: while actively working, the live (drifting) summary title
  // is parked on the demoted secondary line as "now: …", where movement is
  // legitimate. The frozen headline above never moves (muscle memory). Suppressed
  // when the drift would just echo the headline.
  const activeGoal = !isClosed && session.goal?.objective?.trim() ? session.goal : null;
  const activeGoalElapsed = activeGoal ? goalElapsedSeconds(activeGoal, relativeNowMs) : null;
  const driftTitle = getDriftTitle(session, text.title);
  const summary: ReactNode = showSnippet
    ? renderHighlightedText(matchSnippet!, highlightQuery!)
    : activeGoal
      ? (
          <span className="inbox-row-goal-summary" data-testid="session-row-goal-summary">
            <span className="inbox-row-goal-badge">
              ◉ Goal{activeGoalElapsed && activeGoalElapsed > 0 ? ` · ${formatGoalDuration(activeGoalElapsed)}` : ""}
            </span>
            <span className="inbox-row-goal-objective">{activeGoal.objective.trim()}</span>
          </span>
        )
      : signal === "working" && driftTitle
        ? `now: ${driftTitle}`
        : text.subheading;

  const hoverTimerRef = useRef<number | null>(null);
  const clearHover = useCallback(() => {
    if (hoverTimerRef.current != null) {
      window.clearTimeout(hoverTimerRef.current);
      hoverTimerRef.current = null;
    }
  }, []);
  useEffect(() => clearHover, [clearHover]);

  const scheduleHover = useCallback(() => {
    if (!onPrefetch) return;
    clearHover();
    hoverTimerRef.current = window.setTimeout(() => {
      hoverTimerRef.current = null;
      if (allowHoverPrefetch && !allowHoverPrefetch()) return;
      onPrefetch();
    }, HOVER_PREFETCH_DELAY_MS);
  }, [allowHoverPrefetch, clearHover, onPrefetch]);
  const queryClient = useQueryClient();
  const { markDone } = useMarkSessionDone();
  const [hiding, setHiding] = useState(false);

  const handleMarkDone = useCallback(
    async (e: React.MouseEvent) => {
      e.stopPropagation();
      e.preventDefault();
      if (onMarkDone) {
        onMarkDone(thread);
        return;
      }
      await markDone(session.id, session.session_state.last_result_at ?? null, { version: session.preference_version });
    },
    [markDone, onMarkDone, session.id, session.preference_version, session.session_state.last_result_at, thread],
  );

  const isUserHidden = session.user_hidden_from_timeline === true;
  const isSystemHidden = session.hidden_from_default_timeline === true;
  const isHidden = isUserHidden || isSystemHidden;

  const handleToggleVisibility = useCallback(
    async (e: React.MouseEvent) => {
      e.stopPropagation();
      e.preventDefault();
      if (hiding) return;
      setHiding(true);
      const nextHidden = !isHidden;
      try {
        await setSessionTimelineVisibility(session.id, nextHidden);
        queryClient.invalidateQueries({ queryKey: ["agent-sessions"] });
        if (nextHidden) {
          toast(
            (t) => (
              <span className="toast-action">
                <span>Session hidden from timeline</span>
                <button
                  type="button"
                  className="toast-action__btn"
                  onClick={async (event) => {
                    event.stopPropagation();
                    toast.dismiss(t.id);
                    await setSessionTimelineVisibility(session.id, false);
                    queryClient.invalidateQueries({ queryKey: ["agent-sessions"] });
                    toast.success("Restored session to timeline");
                  }}
                >
                  Undo
                </button>
              </span>
            ),
            { duration: 5000 },
          );
        } else {
          toast.success("Session restored to timeline");
        }
      } catch {
        toast.error("Failed to update session visibility");
      } finally {
        setHiding(false);
      }
    },
    [hiding, isHidden, queryClient, session.id],
  );

  return (
    <div
      ref={forwardedRef as Ref<HTMLDivElement>}
      className="inbox-row"
      data-testid="session-row"
      data-session-id={session.id}
      data-thread-id={thread.thread_id}
      data-status={statusTone}
      data-activity-state={session.session_state.activity.state}
      data-activity-observed-at={session.session_state.activity.observed_at ?? undefined}
      data-state-commit-seq={session.session_state.commit_seq ?? undefined}
      data-closed={isClosed || signal === "closed" ? "true" : "false"}
      data-user-hidden={isHidden ? "true" : undefined}
      data-unread={effectiveUnread ? "true" : undefined}
      data-dragging={dragging ? "true" : undefined}
      style={style}
      {...(sortableAttributes ?? { role: "button", tabIndex: 0 })}
      {...(sortableListeners ?? {})}
      // Pressing is the strongest intent there is: start the transcript and
      // the page's code now instead of after the click lands. dnd-kit's own
      // handler (drag to reorder) still runs first.
      onPointerDown={(event) => {
        sortableListeners?.onPointerDown?.(event);
        if (event.button > 0) return; // middle or right press: no intent to open here
        clearHover();
        onPrefetch?.();
        preloadSessionDetailPage();
      }}
      onClick={onClick}
      onKeyDown={(e) => {
        if (e.target === e.currentTarget && (e.key === "Enter" || e.key === " ")) {
          e.preventDefault();
          preloadSessionDetailPage();
          onClick();
        }
      }}
      onMouseEnter={scheduleHover}
      onMouseLeave={clearHover}
      onFocus={(event) => {
        if (event.target !== event.currentTarget) return;
        clearHover();
        onPrefetch?.();
        preloadSessionDetailPage();
      }}
      onBlur={clearHover}
    >
      <span className="inbox-row-glyph">
        <ProviderGlyph provider={provider} size={20} />
      </span>

      <div className="inbox-row-main">
        <div
          className="inbox-row-title"
          {...{ elementtiming: "longhouse-session-row" }}
        >
          {effectiveUnread ? (
            <span
              className="inbox-row-unread-dot"
              data-outcome={unreadOutcome ?? "completed"}
              data-testid="session-row-unread-dot"
              title="Unread result"
              aria-label="Unread result"
            />
          ) : null}
          {isHidden && <span className="inbox-row-hidden-badge">{isUserHidden ? "hidden" : "auto"}</span>}
          {text.title}
        </div>
        {summary ? (
          <div
            className={`inbox-row-summary${showSnippet ? " inbox-row-summary--snippet" : ""}`}
            data-testid={showSnippet ? "session-row-snippet" : undefined}
          >
            {summary}
          </div>
        ) : (
          <div className="inbox-row-summary inbox-row-summary--empty" aria-hidden="true">
            &nbsp;
          </div>
        )}
      </div>

      <span className="inbox-row-activity" data-tone={statusTone} data-signal={signal}>
        <HearthLamp
          sessionKey={thread.thread_id}
          snapshot={hearthSnapshot}
          state={lampState}
          label={statusLabel || timelineSignalLabel(signal)}
          resting={resting}
        />
      </span>

      <span className="inbox-row-mode">
        {modeChip ? (
          <span
            className="inbox-row-mode-chip"
            data-testid="session-row-control"
            data-mode={modeChip.mode}
            title={modeChipTitle ?? undefined}
            aria-label={`${modeChip.label}. ${modeChipTitle}`}
          >
            {modeChip.label}
          </span>
        ) : null}
      </span>

      <span className="inbox-row-source">
        {machine ? <span className="inbox-row-machine" title={`on ${machine}`}>on {machine}</span> : null}
        {branch ? <span className="inbox-row-branch">{branch}</span> : null}
      </span>
      <span className="inbox-row-time">
        <span className="inbox-row-time-text" title={timeLabel}>{ageText}</span>
        {showDoneButton ? (
          <button
            type="button"
            className="inbox-row-done-btn"
            title="Mark Done (move to History)"
            aria-label="Mark Done (move to History)"
            data-testid="session-row-done-button"
            onPointerDown={(event) => event.stopPropagation()}
            onClick={handleMarkDone}
          >
            <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.4" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
              <polyline points="20 6 9 17 4 12" />
            </svg>
          </button>
        ) : null}
        <button
          type="button"
          className="inbox-row-hide-btn"
          title={isHidden ? "Restore to timeline" : "Hide from timeline"}
          aria-label={isHidden ? "Restore to timeline" : "Hide from timeline"}
          data-testid="session-row-hide-button"
          onPointerDown={(event) => event.stopPropagation()}
          onClick={handleToggleVisibility}
        >
          {isHidden ? (
            <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
              <path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z" />
              <circle cx="12" cy="12" r="3" />
            </svg>
          ) : (
            <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
              <path d="M17.94 17.94A10.07 10.07 0 0 1 12 20c-7 0-11-8-11-8a18.45 18.45 0 0 1 5.06-5.94M9.9 4.24A9.12 9.12 0 0 1 12 4c7 0 11 8 11 8a18.5 18.5 0 0 1-2.16 3.19m-6.72-1.07a3 3 0 1 1-4.24-4.24" />
              <line x1="1" y1="1" x2="23" y2="23" />
            </svg>
          )}
        </button>
      </span>
    </div>
  );
});

/**
 * The row's status word, its tone and its lamp, shared by the Timeline row and
 * the session rail so both say the same thing in the same colour.
 */
export function getRowStatus({
  thread,
  relativeNowMs,
  closed,
  unread = false,
}: {
  thread: TimelineSessionCard;
  relativeNowMs: number;
  closed?: boolean;
  unread?: boolean;
}): { statusTone: string; statusLabel: string; signal: TimelineSignal; lampState: StatusLampState } {
  const session = thread.head;
  const timelineStatus = session.session_state.presentation.primary;
  const isClosed = closed ?? isCardClosed(thread);
  const unreadOutcome = session.session_state.last_result_outcome;
  const unreadOutcomeLabel = unreadOutcome === "failed" ? "Failed" : unreadOutcome === "cancelled" ? "Cancelled" : "Finished";
  // Live work and active user prompts always take precedence over the unread
  // result label when a new turn is already running or blocked.
  const rawSignal: TimelineSignal = resolveTimelineSignal(session, { nowMs: relativeNowMs });
  const unreadOverridesPrimary = unread && !isClosed && rawSignal !== "working" && rawSignal !== "attention";
  // The same freshness gate as the session header: a work claim whose
  // `valid_until` has passed on this clock may no longer speak, so a cached
  // row can never keep saying "Using Bash".
  const claimExpired = !unreadOverridesPrimary && !isClosed && workClaimExpired(session.session_state, relativeNowMs);
  const statusTone = unreadOverridesPrimary
    ? (unreadOutcome === "failed" ? "blocked" : "idle")
    : isClosed ? "closed" : claimExpired ? "unknown" : (timelineStatus?.tone ?? "inactive");
  const statusLabel = unreadOverridesPrimary
    ? unreadOutcomeLabel
    : isClosed ? "Closed" : claimExpired ? ACTIVITY_UNCERTAIN_LABEL : (timelineStatus?.label ?? "");
  // Attention signal shared with iOS (waiting / working / quiet / unknown /
  // closed). Drives the row's one status instrument.
  const signal: TimelineSignal = claimExpired ? "unknown" : rawSignal;
  const lampState = getRowLampState({ signal, isClosed, unread: unreadOverridesPrimary, unreadOutcome });
  return { statusTone, statusLabel, signal, lampState };
}

/** One instrument state per row. Unread results and closed rows are decided
 * by the row's own facts before the live signal, matching the label beside it. */
export function getRowLampState({
  signal,
  isClosed,
  unread,
  unreadOutcome,
}: {
  signal: TimelineSignal;
  isClosed: boolean;
  unread: boolean;
  unreadOutcome: string | null | undefined;
}): StatusLampState {
  if (unread) {
    if (unreadOutcome === "failed") return "failed";
    // A cancelled run stopped rather than finished: the flat line, not sage.
    return unreadOutcome === "cancelled" ? "ended" : "done";
  }
  if (isClosed || signal === "closed") return "ended";
  switch (signal) {
    case "working":
      return "working";
    case "attention":
      return "waiting";
    case "unknown":
      return "unknown";
    default:
      return "idle";
  }
}

type ModeChip = { mode: "helm" | "console" | "shadow"; label: string; title: string };

/** The row's mode chip, from the server's `session_state.mode`. The three modes
 * (Helm, Console, Shadow; Longhouse ARCHITECTURE.md) are named by what a
 * person can do from this page, since the mode nouns mean nothing to someone
 * new. An unknown mode omits the chip rather than guessing. */
export function getModeChip(mode: SessionStateFacts["mode"]): ModeChip | null {
  switch (mode) {
    case "helm":
      return {
        mode,
        label: "Steer here",
        title: "Started in a terminal with Longhouse. Messages you send here go to that session.",
      };
    case "console":
      return {
        mode,
        label: "Run here",
        title: "Runs in the background on your machine. Send a message here to start its next turn.",
      };
    case "shadow":
      return {
        mode,
        label: "View only",
        title: "Started outside Longhouse. You can read and search it here, but not send to it.",
      };
    default:
      return null;
  }
}

export function getRowControlPresentation(facts: SessionStateFacts): RowControlPresentation {
  const access = facts.presentation.access;
  // The server drops the access label for a Helm session whose run has ended,
  // because access and continuation are separate axes. Falling through to
  // "Imported transcript ... not steerable" would misdescribe a managed session
  // that Longhouse owns and can resume.
  if (
    !access &&
    facts.mode === "helm" &&
    facts.run?.lifecycle === "ended" &&
    facts.control.actions.start_turn?.state !== "available"
  ) {
    return {
      label: "Ended",
      tone: "search",
      title: "This managed session's run has ended",
    };
  }
  if (!access && facts.control.actions.start_turn?.state === "available") {
    return {
      label: "Ready",
      tone: "search",
      title: "Send a message to continue this session",
    };
  }
  if (!access) return searchOnlyPresentation();
  // `machine_offline` is the one access state that is an outage rather than a
  // capability statement, so it must not share the muted tone that means
  // "searchable history". Every other key stays quiet by design.
  const tone: RowControlTone = access.key === "live_control"
    ? "live"
    : access.key === "reattach"
      ? "reattach"
      : access.key === "machine_offline"
        ? "degraded"
        : access.key === "observe_only"
          ? "observe"
          : "search";
  return {
    label: access.label,
    tone,
    title: access.label,
  };
}

function searchOnlyPresentation(): RowControlPresentation {
  return {
    label: "Search only",
    tone: "search",
    title: "Imported transcript is searchable, but this session is not steerable",
  };
}

export function getRowTimeLabel({
  seenAt,
  seenAtPrefix,
  startedAt,
  relativeNowMs,
}: {
  seenAt: string | null;
  seenAtPrefix: string | null;
  startedAt: string | null;
  relativeNowMs: number;
}): string {
  if (seenAt) {
    const prefix = seenAtPrefix?.trim() || "Updated";
    return `${prefix} ${formatRelativeTime(seenAt, relativeNowMs)}`;
  }
  if (startedAt) {
    return `Started ${formatRelativeTime(startedAt, relativeNowMs)}`;
  }
  return "";
}

/** Bare relative time for the age column ("3m ago", not "Updated 3m ago") —
 * same timestamp selection as getRowTimeLabel, no verb prefix. The activity
 * column already names the verb (finished / failed / using hub / …); the
 * full prefixed string still goes on the age cell's title/aria for a11y. */
export function getRowAgeText({
  seenAt,
  startedAt,
  relativeNowMs,
}: {
  seenAt: string | null;
  startedAt: string | null;
  relativeNowMs: number;
}): string {
  const at = seenAt || startedAt;
  return at ? formatRelativeTime(at, relativeNowMs) : "";
}

/** device_id is usually a bare hostname ("cinder"), but some sources prefix
 * it ("device-cinder") — strip that prefix so the source column's machine
 * label matches what a person actually calls the box. */
function getMachineLabel(deviceId: string | null): string | null {
  if (!deviceId) return null;
  return deviceId.replace(/^device-/, "") || deviceId;
}

function isCardClosed(card: TimelineSessionCard): boolean {
  return isSessionClosed(card.head);
}
