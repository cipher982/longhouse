import { useEffect, useRef, useState } from "react";
import type { AgentSession } from "@/shared/api/agents";
import type { SessionInteractionCapabilities } from "@/shared/session/model";
import { getToolInputRecord } from "@/shared/session/model";
import { resolveToolInfo } from "@/shared/session/model/toolTiers.generated";
import type { SessionActivityFeed } from "./sessionActivityFeed";
import { localDeadlineMs, serverTimeMs } from "@/shared/lib/dateUtils";
import { useWallClock } from "@/shared/hooks/useWallClock";
import { useWindowActivity } from "@/shared/hooks/useWindowActivity";
import { activityEvidenceIsLive } from "@/shared/session/activityEvidence";
import { needsSessionAttention, resolveSessionRuntimeState, sessionHasFailedRun } from "@/shared/session/sessionRuntime";
import {
  getRuntimeDisplayCopy,
  getRuntimeMetaLabel,
} from "@/shared/session/sessionRuntimeDisplay";
import {
  ACTIVITY_UNCERTAIN_LABEL,
  pendingInteractionLabel,
  sessionIsWorking,
  sessionNeedsInteraction,
  workClaimExpired,
} from "@/shared/session/sessionStatus";
import {
  SessionLedger,
  expiryLabel,
  observedAgeLabel,
  type SessionBackgroundInspector,
  type SessionBackgroundTask,
  type SessionLedgerState,
} from "./SessionLedger";
import "./SessionLedger.css";

/**
 * The one home for live state on the session detail page. Rules:
 * - Status is not a control. Self-changing state is plain text in this strip,
 *   directly above the composer and never inside the composer box. Lines, in
 *   order: NEEDS YOU, NOW (main loop, with "Time in this turn"), the idle line,
 *   goal, plan, BACKGROUND. The strip disappears when empty. Four places showed
 *   live state at once before (a tail card, chips, a dropdown-looking roster, a
 *   head line) and the roster looked like a control.
 * - The NOW line names the main loop alone (`presentation.primary.main_label`,
 *   the label without the background suffix); BACKGROUND carries the count.
 * - A chevron marks only a value picker; reveal uses the words Show and Hide.
 * - Stop beside Send stops the turn. Stopping background work lives on the
 *   BACKGROUND line, opens a panel and asks once ("Stop all of it"); there is no
 *   per-item stop because no API exists.
 * - The transcript record is never edited: the turn-end footer is past tense
 *   ("2 agents kept running"), live progress lives only here.
 * - Waiting on background work is read from the served primary
 *   (`delegated_work`), not from `activity.state`, which stays `thinking`.
 */
interface SessionRuntimeStripProps {
  session: AgentSession;
  interaction: Pick<
    SessionInteractionCapabilities,
    "mode" | "isManagedLocalSession" | "capabilityLabel"
  >;
  testId?: string;
  /** Per-frame stream feed; absent when the caller has no live stream. */
  activityFeed?: SessionActivityFeed | null;
  /** Viewer subscription state from the existing workspace stream. */
  streamConnected?: boolean;
  /**
   * Icon-only mode for embedding in the composer's own head row: the
   * headline/elapsed text is redundant with the composer's state line, so
   * only the evidence-disclosure icon renders, as a popover anchored to
   * itself rather than a block that pushes layout.
   */
  compact?: boolean;
}

const INITIAL_CONNECTION_GRACE_MS = 2_000;

function buildBackgroundInspector(
  facts: AgentSession["session_state"],
  nowMs: number,
): SessionBackgroundInspector | null {
  const delegation = facts.delegation;
  if (!delegation || !delegation.observed_at) return null;
  const state = activityEvidenceIsLive(delegation, nowMs) ? delegation.state : "unknown";
  const tasks: SessionBackgroundTask[] = [];
  if (state !== "unknown" || (delegation.recent_items?.length ?? 0) > 0) {
    for (let section = 0; section < 2; section++) {
      const rows = section === 0 ? (state === "unknown" ? [] : delegation.items) : delegation.recent_items;
      for (const task of rows ?? []) {
        const sessionId = task.session_id?.trim() || null;
        const toolCalls = sessionId && typeof task.tool_calls === "number" &&
          Number.isFinite(task.tool_calls) && task.tool_calls >= 0 ? task.tool_calls : null;
        tasks.push({
          id: task.id,
          name: task.description?.trim() || task.id,
          type: task.kind?.trim() || "unknown",
          status: task.status?.trim() || "unknown",
          sessionId,
          latestActivityAt: task.last_activity_at ?? null,
          toolCalls,
          registeredAt: task.registered_at ?? null,
          endedAt: task.ended_at ?? null,
          recent: section === 1,
          nativeProgress: task.native_progress ?? null,
        });
      }
    }
  }
  const hasSubagent = delegation.kinds?.subagent !== undefined;
  const hasAgent = delegation.kinds?.agent !== undefined;
  const subagentCount = hasSubagent || hasAgent
    ? (delegation.kinds?.subagent ?? 0) + (delegation.kinds?.agent ?? 0)
    : undefined;
  let typedCount = 0;
  for (const kind in delegation.kinds) typedCount += delegation.kinds[kind];
  return {
    count: state === "unknown" ? null : delegation.count,
    subagentCount: state === "unknown" ? null : (subagentCount ?? (typedCount === delegation.count ? 0 : null)),
    source: delegation.source ?? null,
    observedAt: delegation.observed_at ?? null,
    validUntil: delegation.valid_until ?? null,
    tasks,
  };
}

function delegatedWorkDetail(inspector: SessionBackgroundInspector | null): string | null {
  if (!inspector) return null;
  const activeTasks = inspector.tasks.filter((task) => !task.recent);
  if (activeTasks.length === 0) return null;
  const subagents = activeTasks.filter((task) => task.type === "subagent");
  const lead = subagents[0] ?? activeTasks[0];
  // The server words the step (intent, tool phrase, or "Thinking").
  const step = lead.nativeProgress?.step_label?.trim() || null;
  const leadSummary = [lead.name, step].filter(Boolean).join(" · ");
  if (!leadSummary) return null;
  const totalActive = Math.max(
    inspector.count ?? activeTasks.length,
    activeTasks.length,
  );
  const extra = totalActive - 1;
  return extra > 0 ? `${leadSummary} (+${extra} more)` : leadSummary;
}


type ProviderEvidence = Pick<SessionLedgerState, "tone"> & {
  sessionId: string;
  resultAt: string | null | undefined;
  streamConnected: boolean;
  providerEvidenceIdentity: string | null;
  preInterruptionEvidenceIdentity: string | null;
  hadObservedWork: boolean;
  interrupted: boolean;
};

/**
 * The provider observation is deliberately narrower than the stream frame:
 * heartbeats and connection handshakes carry no provider activity identity.
 * `valid_until` is omitted because renewing a window is not new evidence.
 */
export function providerEvidenceIdentity(
  activity:
    | {
        state?: string | null;
        tool?: string | null;
        source?: string | null;
        observed_at?: string | null;
      }
    | null
    | undefined,
): string | null {
  if (!activity?.observed_at) return null;
  return JSON.stringify([
    activity.observed_at,
    activity.state ?? null,
    activity.tool ?? null,
    activity.source ?? null,
  ]);
}

export type ProviderEvidenceNoticeAction = "show" | "clear" | "retain";

export interface ProviderEvidenceTransition {
  snapshot: ProviderEvidence;
  notice: string | null;
  noticeAction: ProviderEvidenceNoticeAction;
}

export function advanceProviderEvidenceTransition(
  previous: ProviderEvidence | null,
  current: ProviderEvidence,
  outcome: string | null | undefined,
): ProviderEvidenceTransition {
  if (!previous || previous.sessionId !== current.sessionId) {
    return {
      snapshot: {
        ...current,
        preInterruptionEvidenceIdentity: current.providerEvidenceIdentity,
        hadObservedWork: current.tone === "working",
        interrupted: false,
      },
      notice: null,
      noticeAction: "clear",
    };
  }
  if (
    current.tone === "quiet" &&
    current.resultAt &&
    current.resultAt !== previous.resultAt
  ) {
    return {
      snapshot: {
        ...current,
        preInterruptionEvidenceIdentity: current.providerEvidenceIdentity,
        hadObservedWork: false,
        interrupted: false,
      },
      notice: outcome ? `Turn ended · ${outcome}.` : "Turn ended.",
      noticeAction: "show",
    };
  }

  const hadObservedWork =
    previous.hadObservedWork || current.tone === "working";
  const interrupted =
    previous.interrupted ||
    (hadObservedWork &&
      (!current.streamConnected || current.tone === "unknown"));
  const preInterruptionEvidenceIdentity = previous.interrupted
    ? previous.preInterruptionEvidenceIdentity
    : interrupted
      ? previous.providerEvidenceIdentity
      : current.providerEvidenceIdentity;
  const refreshed =
    interrupted &&
    hadObservedWork &&
    current.tone === "working" &&
    current.streamConnected &&
    preInterruptionEvidenceIdentity !== null &&
    current.providerEvidenceIdentity !== null &&
    current.providerEvidenceIdentity !== preInterruptionEvidenceIdentity;
  const snapshot = {
    ...current,
    preInterruptionEvidenceIdentity,
    hadObservedWork,
    interrupted: refreshed ? false : interrupted,
  };
  if (refreshed) {
    return {
      snapshot,
      notice: "Fresh provider evidence restored.",
      noticeAction: "show",
    };
  }

  const shouldClear =
    previous.tone !== current.tone ||
    previous.resultAt !== current.resultAt ||
    previous.streamConnected !== current.streamConnected ||
    current.tone === "unknown" ||
    current.tone === "attention";
  return {
    snapshot,
    notice: null,
    noticeAction: shouldClear ? "clear" : "retain",
  };
}

/**
 * A stale activity observation is served as what was last seen ("Last observed
 * idle"), never as a current state. Its age is the reader's actual question, so
 * it belongs on the headline rather than inside the evidence disclosure.
 */
export function withObservationAge(
  headline: string,
  primary:
    | { key?: string | null; observed_at?: string | null }
    | null
    | undefined,
  nowMs: number,
): string {
  if (primary?.key !== "no_recent_activity" || !primary.observed_at)
    return headline;
  const observedMs = Date.parse(primary.observed_at);
  if (Number.isNaN(observedMs)) return headline;
  const seconds = Math.floor((serverTimeMs(nowMs) - observedMs) / 1_000);
  if (seconds < 0) return headline;
  if (seconds < 60) return `${headline} \u00B7 just now`;
  if (seconds < 3_600)
    return `${headline} \u00B7 ${Math.floor(seconds / 60)}m ago`;
  if (seconds < 86_400)
    return `${headline} \u00B7 ${Math.floor(seconds / 3_600)}h ago`;
  return `${headline} \u00B7 ${Math.floor(seconds / 86_400)}d ago`;
}

// Ledger facts use the words the rest of the session UI already shows, never
// the raw enum: the served label for each activity state
// (session_state_contract._primary) and this strip's own wording for a host.
const ACTIVITY_STATE_LABELS: Record<AgentSession["session_state"]["activity"]["state"], string> = {
  thinking: "Thinking",
  executing: "Running",
  quiescent: "Idle",
  blocked: "Blocked",
  stalled: "Stalled",
  unknown: "Activity unknown",
};

const HOST_STATE_LABELS: Record<AgentSession["session_state"]["host"]["state"], string> = {
  online: "Online",
  reconnecting: "Reconnecting",
  offline: "Offline",
  unknown: "Unknown",
};

/** "expires in 12s", "expired 3m ago", "not bounded": a claim's window as the ledger words it. */
function evidenceWindowLabel(validUntil: string | null | undefined, nowMs: number): string {
  const label = expiryLabel(validUntil ?? null, nowMs);
  return validUntil && localDeadlineMs(validUntil) > nowMs ? `expires ${label}` : label;
}

/** Build Ledger copy strictly from canonical facts plus the viewer's stream evidence. */
export function buildSessionLedgerState(
  session: AgentSession,
  interaction: SessionRuntimeStripProps["interaction"],
  nowMs: number,
  streamConnected: boolean,
  activityFeed: SessionActivityFeed | null = null,
  initialConnectionGrace = false,
  activityStartedMs?: number,
): SessionLedgerState {
  const runtime = resolveSessionRuntimeState(session);
  const facts = runtime.stateFacts;
  const display = getRuntimeDisplayCopy(runtime);
  const backgroundInspector = buildBackgroundInspector(facts, nowMs);
  const closedSession = facts.disposition.state === "closed";
  const rawProviderWorking =
    facts.activity.state === "thinking" || facts.activity.state === "executing";
  const openSession = !closedSession && facts.working_set === "open";
  const pending = openSession && needsSessionAttention(session);
  const failedRun = openSession && sessionHasFailedRun(session);
  const inInitialConnectionGrace = initialConnectionGrace && openSession;
  const evidenceLive = activityEvidenceIsLive(facts.activity, nowMs);
  // The viewer's socket is not provider evidence: a connected stream only means
  // updates can arrive, so `connecting` and `disconnected` belong on the
  // connection line, never on the activity claim. `valid_until` is what bounds
  // a work claim, and it is the reader's clock that retires it.
  const activityDemoted = workClaimExpired(facts, nowMs);
  // A host we positively observed offline can retract a work claim the same
  // window has not expired yet, but it may never *add* an alarm: an idle
  // session stays idle rather than reading "Activity uncertain" because the
  // laptop is asleep. The warm escalation for an unreachable machine lives on
  // the access/capability axis, which is the surface that owns the action.
  const hostOffline = openSession && facts.host.state === "offline";
  // A dropped connection is no evidence about the work: it only names itself.
  const hostReconnecting = openSession && facts.host.state === "reconnecting";
  const hostRetractsClaim = rawProviderWorking && hostOffline;
  const transcriptConcern =
    openSession && facts.transcript.convergence === "lagging";
  const providerWorking = sessionIsWorking(facts, nowMs);
  const viewerNeedsDisclosure =
    openSession &&
    (hostRetractsClaim || transcriptConcern || activityDemoted);
  const tone: SessionLedgerState["tone"] = !openSession
    ? "quiet"
    : pending
      ? "attention"
      : failedRun
        ? "quiet"
        : viewerNeedsDisclosure
          ? "unknown"
          : evidenceLive && sessionNeedsInteraction(facts, nowMs)
            ? "attention"
            : providerWorking
              ? "working"
              : "quiet";
  const headline = pending
    ? pendingInteractionLabel(facts)
    : failedRun
      ? display.headline
      : tone === "unknown"
        ? ACTIVITY_UNCERTAIN_LABEL
        : withObservationAge(display.headline, facts.presentation.primary, nowMs);
  const preview = session.transcript_preview;
  const input = getToolInputRecord(preview?.tool_input_json);
  const inputDetail =
    input?.command ?? input?.summary ?? input?.file_path ?? input?.path ?? input?.pattern;
  // `$ ` marks a shell line. Only a tool labelled Shell runs one; any other
  // tool's live line is its summary, shown plainly.
  const shellCommand =
    typeof input?.command === "string" &&
    !!preview?.tool_name &&
    resolveToolInfo(preview.tool_name).label === "Shell";
  // A loop waiting on its background work is not running the tool in its
  // preview: the served label names what it waits on.
  const waitingOnBackground = facts.presentation.primary?.key === "delegated_work";
  // Nor is a loop compacting its context: the preview is the call before it.
  const compacting = facts.presentation.primary?.key === "compacting";
  const literalDetail =
    rawProviderWorking &&
    !waitingOnBackground &&
    !compacting &&
    preview &&
    !preview.is_stale &&
    typeof inputDetail === "string" &&
    inputDetail.trim()
      ? `${shellCommand ? "$ " : ""}${inputDetail.trim().split(/\r?\n/, 1)[0]}`
      : null;
  const delegatedDetail =
    facts.presentation.primary?.key === "delegated_work" && (tone === "working" || tone === "quiet")
      ? delegatedWorkDetail(backgroundInspector)
      : null;
  const detail =
    literalDetail ??
    (pending
      ? "A response is required before another message."
      : hostOffline
        ? "The host is offline; the agent may still be running."
        : tone === "unknown"
          ? hostReconnecting
            ? "Longhouse lost its connection to the machine; the agent may still be running."
            : transcriptConcern
              ? "Transcript is lagging the observed session state."
              : "No fresh provider evidence. The agent may still be working."
          : delegatedDetail ?? display.detail);
  const connection: SessionLedgerState["connection"] = !openSession
    ? "recorded"
    : streamConnected
      ? "connected"
      : inInitialConnectionGrace
        ? "checking"
        : "reconnecting";
  const observation = !openSession
    ? "Recorded snapshot · no live updates"
    : inInitialConnectionGrace
      ? "Checking updates"
      : streamConnected
        ? pending
          ? "Waiting for your response"
          : hostOffline || hostReconnecting
            ? `Host is ${hostOffline ? "offline" : "reconnecting"}`
            : transcriptConcern
              ? "Transcript is lagging"
              : tone === "working"
                ? "Provider evidence is still valid"
                : tone === "unknown"
                  ? "Provider activity is unconfirmed"
                  : "No active work reported"
        : tone === "unknown"
          ? "Updates disconnected · the agent may still be running"
          : "Updates disconnected";
  const observedMs =
    activityStartedMs ??
    Date.parse(
      facts.activity.observed_at ??
        facts.presentation.primary?.observed_at ??
        "",
    );
  const elapsedSeconds =
    tone === "working" && Number.isFinite(observedMs)
      ? Math.max(0, Math.floor((serverTimeMs(nowMs) - observedMs) / 1_000))
      : tone === "quiet" && facts.last_result_at && session.last_turn && session.last_turn.duration_ms >= 1_000
        ? Math.floor(session.last_turn.duration_ms / 1_000)
        : null;
  const primary = facts.presentation.primary;
  const host = facts.host;
  const runtimeMeta = getRuntimeMetaLabel(runtime, nowMs);
  const primaryLabel = primary?.label ?? "Activity unknown";
  const activityLabel = ACTIVITY_STATE_LABELS[facts.activity.state] ?? facts.activity.state;
  // The activity axis only when it says something the served label does not.
  // A provider holding its turn open while it waits on background work, or
  // compacting its context, still reports thinking; the served label already
  // says which.
  const providerEvidence =
    activityLabel === primaryLabel || waitingOnBackground || compacting
      ? primaryLabel
      : `${primaryLabel} · ${activityLabel}`;
  return {
    tone,
    headline,
    detail,
    detailKind: literalDetail ? "literal" : delegatedDetail ? "delegated" : "explanation",
    observation,
    connection,
    animateWork: tone === "working" && providerWorking && streamConnected,
    elapsedSeconds,
    outputAgeSeconds: null,
    heartbeatAgeMs: openSession
      ? (activityFeed?.heartbeatAgeMs() ?? null)
      : null,

    backgroundInspector,
    receiptMarks: [],
    facts: [
      {
        label: "Transport",
        value: connection,
      },
      {
        label: "Provider evidence",
        value: `${providerEvidence}; ${evidenceWindowLabel(facts.activity.valid_until, nowMs)}`,
        title: facts.activity.valid_until ?? undefined,
      },
      {
        label: "Host",
        value: `${HOST_STATE_LABELS[host.state] ?? host.state} · last changed ${observedAgeLabel(host.observed_at ?? null, nowMs)}`,
        title: host.observed_at ?? undefined,
      },
      { label: "Transcript", value: facts.transcript.convergence },
      { label: "Control", value: interaction.capabilityLabel },
      ...(runtimeMeta ? [{ label: "Runtime", value: runtimeMeta }] : []),
    ],
  };
}

export function SessionRuntimeStrip({
  session,
  interaction,
  testId,
  activityFeed = null,
  streamConnected = false,
  compact = false,
}: SessionRuntimeStripProps) {
  const closed = session.session_state.disposition.state === "closed";
  const windowActivity = useWindowActivity();
  const [disclosureOpen, setDisclosureOpen] = useState(false);
  const [graceExpired, setGraceExpired] = useState(false);
  const [expiryTick, setExpiryTick] = useState(0);
  const facts = session.session_state;
  const rawWorking =
    facts.activity.state === "thinking" || facts.activity.state === "executing";
  const validUntilMs = localDeadlineMs(facts.presentation.signal?.valid_until ?? facts.activity.valid_until);
  const renderNowMs = Date.now();
  const hasFutureExpiry =
    !closed && Number.isFinite(validUntilMs) && validUntilMs > renderNowMs;
  // Compact mode hides the headline and elapsed clock via CSS, leaving only
  // the info disclosure button. Do not tick at 1 Hz while the popover is closed.
  const tickClock =
    !closed &&
    (!compact ? rawWorking || hasFutureExpiry || disclosureOpen : disclosureOpen);
  const clockIntervalMs = windowActivity === "ambient" ? 15_000 : 1_000;
  const clockedNowMs = useWallClock(tickClock, clockIntervalMs);
  const nowMs = tickClock ? clockedNowMs : renderNowMs;
  // When not ticking at 1 Hz, schedule one single wakeup at valid_until so
  // work-claim expiry still transitions on time without a 1 Hz interval.
  useEffect(() => {
    if (tickClock || !hasFutureExpiry) return;
    const delay = Math.min(2_147_483_647, Math.max(50, validUntilMs - Date.now() + 25));
    const timer = window.setTimeout(() => setExpiryTick((n) => n + 1), delay);
    return () => window.clearTimeout(timer);
  }, [tickClock, hasFutureExpiry, validUntilMs, expiryTick]);
  const startupRef = useRef<{
    sessionId: string;
    startedAt: number;
    connected: boolean;
  } | null>(null);
  if (startupRef.current?.sessionId !== session.id) {
    startupRef.current = {
      sessionId: session.id,
      startedAt: nowMs,
      connected: streamConnected,
    };
  } else if (streamConnected && startupRef.current) {
    startupRef.current.connected = true;
  }
  const startup = startupRef.current;
  const awaitingInitialGrace =
    !closed &&
    session.session_state.working_set === "open" &&
    !streamConnected &&
    startup !== null &&
    !startup.connected;
  useEffect(() => {
    setGraceExpired(false);
    if (!awaitingInitialGrace || !startup) return;
    const remaining = INITIAL_CONNECTION_GRACE_MS - (Date.now() - startup.startedAt);
    if (remaining <= 0) {
      setGraceExpired(true);
      return;
    }
    const timer = window.setTimeout(() => setGraceExpired(true), remaining);
    return () => window.clearTimeout(timer);
  }, [awaitingInitialGrace, session.id, startup]);
  const initialConnectionGrace =
    awaitingInitialGrace &&
    !graceExpired &&
    nowMs - startup.startedAt < INITIAL_CONNECTION_GRACE_MS;
  const observedMs = Date.parse(
    facts.activity.observed_at ?? facts.presentation.primary?.observed_at ?? "",
  );
  const activityKey = `${session.id}:${facts.activity.state}:${facts.activity.tool ?? ""}:${facts.last_result_at ?? ""}`;
  const elapsedAnchor = useRef<{ key: string; start: number } | null>(null);
  if (elapsedAnchor.current?.key !== activityKey) {
    elapsedAnchor.current = Number.isFinite(observedMs)
      ? { key: activityKey, start: observedMs }
      : null;
  } else if (Number.isFinite(observedMs)) {
    elapsedAnchor.current.start = Math.min(
      elapsedAnchor.current.start,
      observedMs,
    );
  }
  const state = buildSessionLedgerState(
    session,
    interaction,
    nowMs,
    streamConnected,
    closed ? null : activityFeed,
    initialConnectionGrace,
    elapsedAnchor.current?.start,
  );
  const runtimeEvidence =
    resolveSessionRuntimeState(session).stateFacts.activity;
  const evidenceIdentity = providerEvidenceIdentity(runtimeEvidence);
  const lastResultAt = session.session_state.last_result_at;
  const lastResultOutcome = session.session_state.last_result_outcome;
  const previousTransitionRef = useRef<ProviderEvidence | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  useEffect(() => {
    const currentTransition: ProviderEvidence = {
      sessionId: session.id,
      tone: state.tone,
      resultAt: lastResultAt,
      streamConnected,
      providerEvidenceIdentity: evidenceIdentity,
      preInterruptionEvidenceIdentity: null,
      hadObservedWork: false,
      interrupted: false,
    };
    const transition = advanceProviderEvidenceTransition(
      previousTransitionRef.current,
      currentTransition,
      lastResultOutcome,
    );
    previousTransitionRef.current = transition.snapshot;
    if (transition.noticeAction === "show") {
      setNotice(transition.notice);
    } else if (transition.noticeAction === "clear") {
      setNotice(null);
    }
  }, [
    evidenceIdentity,
    lastResultAt,
    lastResultOutcome,
    session.id,
    state.tone,
    streamConnected,
  ]);
  useEffect(() => {
    if (!notice) return;
    const timer = window.setTimeout(() => setNotice(null), 4_000);
    return () => window.clearTimeout(timer);
  }, [notice]);
  return (
    <div
      className={`session-runtime-strip${compact ? " session-runtime-strip--compact" : ""}`}
      data-testid={testId}
      data-strip-tone={
        state.tone === "working"
          ? "live"
          : state.tone === "attention"
            ? "attention"
            : "idle"
      }
      data-stream-connected={streamConnected ? "true" : "false"}
    >
      <SessionLedger
        state={state}
        surface={compact ? "composer" : "ledger"}
        notice={notice}
        activityFeed={compact || state.connection === "recorded" ? null : activityFeed}
        onDisclosureToggle={setDisclosureOpen}
        testId="live-work-ribbon"
      />
    </div>
  );
}
