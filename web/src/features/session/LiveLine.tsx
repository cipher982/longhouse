import { useEffect, useLayoutEffect, useMemo, useRef, useState, type CSSProperties } from "react";
import { useWallClock } from "@/shared/hooks/useWallClock";
import { useWindowActivity } from "@/shared/hooks/useWindowActivity";
import {
  AGENTS_BACK,
  callText,
  declaredTimeoutSeconds,
  getToolTargetText,
  LIVE_LINE_ID,
  LIVE_OUTPUT_LINES,
  liveStepBesideAgents,
  liveOutput,
  type LiveStep,
  type ToolInteraction,
} from "@/shared/session/model";
import { isActiveWorker, isBackThisTurn } from "@/shared/session/model/agentWave";
import { sessionIsWorking } from "@/shared/session/sessionStatus";
import { agoWords, type TimelineLiveness } from "./RunningCallRow";
import { formatElapsedClock } from "./sessionHeaderState";
import { AgentBranches } from "./AgentBranches";
import type { RosterWorker } from "./subagentRoster";

/** A call that returns is often followed by the next within this: the line goes from one to the other without "Thinking" between. */
const BETWEEN_CALLS_MS = 250;
/** The old text's fade-out (`tl-live-out`). */
const LEAVE_MS = 120;
/** A step shorter than this never shows a clock. */
const CLOCK_FROM_S = 2;
/** The timeout's bar shows once this much of it is spent, and warns near its end. */
const BAR_FROM = 0.05;
const NEAR_TIMEOUT = 0.85;
/** The line is at its warmest after ten minutes; the first seconds barely warm it. */
const HOTTEST_S = 600;
/** A step the stream shows before any state read has caught up is trusted this long. */
const STREAM_AHEAD_MS = 60_000;

const heatOf = (seconds: number) => Math.min(1, Math.log1p(seconds) / Math.log1p(HOTTEST_S)) ** 1.6;

const stepKey = (step: LiveStep | null) => (step ? `${step.kind}:${step.calls[0]?.key ?? step.label ?? ""}` : "rest");

/** `step`, but a moment of thinking between two calls is not shown. */
function useSettledStep(step: LiveStep | null): LiveStep | null {
  const [shown, setShown] = useState(step);
  const waits = shown?.kind === "tool" && step?.kind === "thinking";
  useEffect(() => {
    if (!waits) return;
    const timer = window.setTimeout(() => setShown(step), BETWEEN_CALLS_MS);
    return () => window.clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- a new thinking object is the same thinking
  }, [waits]);
  // The rest is drawn as it comes.
  if (!waits && shown !== step) setShown(step);
  return waits ? shown : step;
}

/** Its rows, not the line, say what runs in the background. */
const isAboutAgents = (step: LiveStep | null, working: number) =>
  step?.kind === "background" && step.calls.length === 0 && (working > 0 || step.label === AGENTS_BACK);

const LABEL = { thinking: "Thinking", writing: "Writing" } as const;

function StepText({ step, isAgentsOnly = false }: { step: LiveStep; isAgentsOnly?: boolean }) {
  if (step.kind === "thinking" || step.kind === "writing") return <span className="tl-live__text">{step.label ?? LABEL[step.kind]}</span>;
  const [first, ...others] = step.calls;
  const { command, name, text } = first ? callText(first) : { command: null, name: null, text: step.label };
  return (
    <>
      {command ? (
        <>
          <span className="tl-live__prompt" aria-hidden="true">$</span>
          <span className="tl-live__command">{command}</span>
          {text ? <span className="tl-live__why">{text}</span> : null}
        </>
      ) : (
        <>
          {name ? <span className="tl-live__name">{name}</span> : null}
          <span className="tl-live__text">{text}</span>
        </>
      )}
      {others.length > 0 ? <span className="tl-live__note">+{others.length} more running</span> : null}
      {step.kind === "background" && !isAgentsOnly ? <span className="tl-live__note">in background</span> : null}
    </>
  );
}

/** The whole command, and what it printed so far. */
function CallDetail({ call }: { call: ToolInteraction }) {
  const { command, text } = callText(call);
  const target = getToolTargetText(call);
  const output = liveOutput(call, LIVE_OUTPUT_LINES);
  return (
    <div className="tl-live__call">
      {text ? <p className="tl-live__purpose">{text}</p> : null}
      {target ? <pre className="tl-live__full">{command ? `$ ${target}` : target}</pre> : null}
      {output ? <pre className="tl-live__output" data-testid="session-live-output">{output}</pre> : null}
    </div>
  );
}

/**
 * The line that always closes an open session's transcript: what the agent
 * thinks, writes or waits on right now. It keeps its height whatever it says,
 * at rest too, so no step ever moves the page. The longer a call runs the
 * warmer it gets. A click opens the whole command and its newest output. The
 * subagents at work branch off under it, the one place the page says so.
 */
export function LiveLine({ step: latest, liveness, provider, agents, turnStartMs = null }: {
  step: LiveStep | null;
  liveness: TimelineLiveness;
  provider: string | null;
  /** The session's subagents. Those at work hang off the line. */
  agents: readonly RosterWorker[];
  /** When the running turn began: an agent it started counts until the turn ends. */
  turnStartMs?: number | null;
}) {
  const working = agents.filter(isActiveWorker).length;
  const back = agents.filter((agent) => agent.status === "done" && isBackThisTurn(agent, turnStartMs)).length;
  const step = useSettledStep(useMemo(() => liveStepBesideAgents(latest, working), [latest, working]));
  const isAgentsOnly = isAboutAgents(step, working);
  const key = stepKey(step);
  const windowActivity = useWindowActivity();
  const nowMs = Math.max(Date.now(), useWallClock(step !== null, windowActivity === "ambient" ? 15_000 : 1_000));

  // The served work claim is only good for so long. Past it the clock stops at
  // the last signal and the line says how old that is.
  const { facts } = liveness;
  const signalMs = Date.parse(facts.activity.observed_at ?? "");
  const startedMs = step?.sinceMs ?? 0;
  const isAhead = !(signalMs >= startedMs) && nowMs - startedMs < STREAM_AHEAD_MS;
  // A host seen offline or stale retracts the claim, as the status strip has it.
  const isHostGone = facts.host?.state === "offline" || facts.host?.state === "stale";
  const isSure = !isHostGone && (sessionIsWorking(facts, nowMs) || isAhead || isAgentsOnly);
  const until = isSure || !Number.isFinite(signalMs) ? nowMs : signalMs;
  const seconds = step?.sinceMs != null ? Math.max(0, (until - step.sinceMs) / 1_000) : null;
  const timeout = step?.kind === "tool" ? declaredTimeoutSeconds(step.calls[0], provider) : null;
  const spent = timeout && seconds != null ? Math.min(1, seconds / timeout) : 0;
  const heat = step?.kind === "tool" && isSure ? heatOf(seconds ?? 0) : step?.kind === "background" ? 0.35 : 0;

  const [openKey, setOpenKey] = useState<string | null>(null);
  const canOpen = (step?.calls.length ?? 0) > 0;
  const isOpen = canOpen && openKey === key;

  // The step that just left fades out under the next one.
  const [leaving, setLeaving] = useState<{ key: string; step: LiveStep; isAgentsOnly: boolean } | null>(null);
  const previous = useRef({ key, step, isAgentsOnly });
  useLayoutEffect(() => {
    const was = previous.current;
    previous.current = { key, step, isAgentsOnly };
    if (was.key === key || !was.step) return;
    setLeaving({ key: was.key, step: was.step, isAgentsOnly: was.isAgentsOnly });
    const timer = window.setTimeout(() => setLeaving(null), LEAVE_MS);
    return () => window.clearTimeout(timer);
  }, [key, step, isAgentsOnly]);

  return (
    <div
      id={LIVE_LINE_ID}
      className="tl-live"
      data-testid="session-live-line"
      data-row-kind="live-line"
      data-step={step?.kind ?? "rest"}
      data-agents={isAgentsOnly ? "true" : undefined}
      data-unsure={step && !isSure ? "true" : undefined}
      data-near={spent >= NEAR_TIMEOUT ? "true" : undefined}
      style={{ "--live-heat": heat.toFixed(3) } as CSSProperties}
    >
      <button
        type="button"
        className="tl-live__line"
        disabled={!canOpen}
        aria-expanded={canOpen ? isOpen : undefined}
        aria-label={step ? undefined : "The agent is at rest"}
        onClick={() => setOpenKey(isOpen ? null : key)}
      >
        <span className="tl-live__node" aria-hidden="true">
          <i className="tl-live__glow" />
          <i className="tl-live__ring" />
          <i className="tl-live__pip" />
          <i className="tl-live__nib" />
        </span>
        <span className="tl-live__spur" aria-hidden="true" />
        {leaving ? (
          <span key={`leaving:${leaving.key}`} className="tl-live__row is-leaving" aria-hidden="true">
            <StepText step={leaving.step} isAgentsOnly={leaving.isAgentsOnly} />
          </span>
        ) : null}
        {step ? (
          <span key={key} className="tl-live__row">
            <StepText step={step} isAgentsOnly={isAgentsOnly} />
            {isAgentsOnly && working > 0 && back > 0 ? <span className="tl-live__note">{back} back</span> : null}
            {isSure ? null : (
              <span className="tl-live__note">
                no signal from {liveness.host ?? "the machine"}
                {Number.isFinite(signalMs) ? ` for ${agoWords((nowMs - signalMs) / 1_000)}` : ""}
              </span>
            )}
            {seconds != null && (seconds >= CLOCK_FROM_S || timeout) ? (
              <span className="tl-live__clock" data-testid="session-live-clock">
                {formatElapsedClock(seconds)}
                {timeout ? <span className="tl-live__timeout"> / {formatElapsedClock(timeout)}</span> : null}
              </span>
            ) : null}
          </span>
        ) : null}
        {spent >= BAR_FROM ? (
          <span className="tl-live__bar" aria-hidden="true">
            <i style={{ transform: `scaleX(${spent})` }} />
          </span>
        ) : null}
      </button>
      {isOpen ? (
        <div className="tl-live__detail" data-testid="session-live-detail">
          {step!.calls.map((call) => (
            <CallDetail key={call.key} call={call} />
          ))}
        </div>
      ) : null}
      <AgentBranches workers={agents} turnStartMs={turnStartMs} isAtRest={step === null} stoppedAtMs={isHostGone && Number.isFinite(signalMs) ? signalMs : null} />
    </div>
  );
}
