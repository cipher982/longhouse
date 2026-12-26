import { useEffect, useLayoutEffect, useRef, useState, type CSSProperties, type ReactNode } from "react";
import { Link, useLocation } from "react-router";
import { flattenSubagentTree, subagentLabel, subagentLiveTone } from "@/shared/session/model/subagents";
import type { SubagentChild } from "@/shared/session/model";
import { formatTurnDuration } from "@/shared/session/model";
import { useWallClock } from "@/shared/hooks/useWallClock";
import { useWindowActivity } from "@/shared/hooks/useWindowActivity";
import { instantMs, serverTimeMs } from "@/shared/lib/dateUtils";
import { formatElapsedClock } from "./sessionHeaderState";
import { isActiveWorker, type Worker } from "./subagentRoster";
import "./subagent-rows.css";

/** A wide fan-out may not push the conversation off the screen. */
const ROWS_SHOWN = 6;
const NAMES_SHOWN = 3;
/** An older start is some earlier run's, not this one's. */
const LONGEST_RUN_S = 86_400;

/** Opens an agent's own transcript; its back arrow returns here. */
function AgentLink({ sessionId, className, label, children }: { sessionId: string; className?: string; label?: string; children: ReactNode }) {
  const { pathname } = useLocation();
  return (
    <Link className={className} aria-label={label} to={`/timeline/${sessionId}`} state={{ from: pathname }}>
      {children}
    </Link>
  );
}

function AgentRow({ worker, nowMs }: { worker: Worker; nowMs: number }) {
  const active = isActiveWorker(worker);
  const startedMs = instantMs(worker.startedAt);
  const seconds = Number.isFinite(startedMs) ? Math.max(0, (serverTimeMs(nowMs) - startedMs) / 1_000) : Infinity;
  const clock = active
    ? seconds <= LONGEST_RUN_S ? formatElapsedClock(seconds) : null
    : worker.durationMs ? formatTurnDuration(worker.durationMs) : null;
  const status = worker.status === "unknown" ? "no recent update" : worker.status;
  // "Waiting for the bench" already says it waits, where the step is drawn.
  const isSaid = active && worker.step?.toLowerCase().startsWith(status);
  const content = (
    <>
      <span className="tl-agent__dot" aria-hidden="true" />
      <span className="tl-agent__title">{worker.title}</span>
      <span className={worker.status === "running" ? "sr-only" : `tl-agent__status${isSaid ? " is-said" : ""}`}>{status}</span>
      <span className="tl-agent__step">{active ? worker.step : null}</span>
      {clock ? <span className="tl-agent__clock">{clock}</span> : null}
    </>
  );
  return (
    <li className="tl-agent" data-status={worker.status} data-testid="subagent-row" style={{ "--depth": Math.min(4, worker.depth) } as CSSProperties}>
      {worker.sessionId
        ? <AgentLink className="tl-agent__line" sessionId={worker.sessionId}>{content}</AgentLink>
        : <span className="tl-agent__line" title="Its transcript has not arrived">{content}</span>}
    </li>
  );
}

/**
 * One line per agent: what it is, what it is doing, how long it has run.
 *
 * `holdsHeight` is for the list that ends the transcript. Giving height back
 * there drops every line under a reader pinned to the bottom each time an agent
 * finishes, so it stays as tall as it has been until it is scrolled out of sight.
 */
export function AgentRows({ workers, label, stoppedAtMs = null, holdsHeight = false }: {
  workers: readonly Worker[];
  label: string;
  /** The machine's last word, once it is out of reach: no clock runs past it. */
  stoppedAtMs?: number | null;
  holdsHeight?: boolean;
}) {
  const [showsAll, setShowsAll] = useState(false);
  const boxRef = useRef<HTMLDivElement>(null);
  const [held, setHeld] = useState(0);
  useLayoutEffect(() => {
    const box = boxRef.current;
    if (!box) return;
    const height = (box.firstElementChild as HTMLElement | null)?.offsetHeight ?? 0;
    if (height > held) setHeld(height);
    // The rail ends at the last line drawn, not in the space held under it.
    box.closest<HTMLElement>(".timeline-pane__rows")?.style.setProperty("--live-held-blank", `${Math.max(0, held - height)}px`);
  }, [workers, showsAll, held]);
  useEffect(() => {
    const box = boxRef.current;
    if (!box || !held || typeof IntersectionObserver === "undefined") return;
    const observer = new IntersectionObserver(([entry]) => {
      if (!entry.isIntersecting) setHeld(0);
    });
    observer.observe(box);
    return () => observer.disconnect();
  }, [held]);
  const interval = useWindowActivity() === "ambient" ? 15_000 : 1_000;
  const wallMs = Math.max(Date.now(), useWallClock(stoppedAtMs === null && workers.some(isActiveWorker), interval));
  const nowMs = stoppedAtMs ?? wallMs;
  // One more row costs what the button that hides it would.
  const cut = showsAll || workers.length <= ROWS_SHOWN + 1 ? workers.length : ROWS_SHOWN;
  const list = workers.length === 0 ? null : (
    <ul className="tl-agents" aria-label={label} data-testid="subagent-rows">
      {workers.slice(0, cut).map((worker) => <AgentRow key={worker.key} worker={worker} nowMs={nowMs} />)}
      {cut < workers.length ? (
        <li className="tl-agent">
          <button type="button" className="tl-agent__line tl-agent__more" onClick={() => setShowsAll(true)}>
            {workers.length - cut} more
          </button>
        </li>
      ) : null}
    </ul>
  );
  if (!holdsHeight) return list;
  return <div ref={boxRef} data-testid="subagent-rows-held" style={held ? { minHeight: held } : undefined}>{list}</div>;
}

/** The agents a folded stretch of work started, by name. Whether they still run is the live line's to say. */
export function LaunchedAgents({ agents, summary, onShowAll }: {
  agents: readonly SubagentChild[];
  /** What the row already says; a name in it is not said twice. */
  summary: string;
  onShowAll: () => void;
}) {
  const started = flattenSubagentTree([...new Map(agents.map((agent) => [agent.session_id, agent])).values()])
    .filter(({ depth }) => depth === 0)
    .map(({ child }) => child);
  if (started.length === 0) return null;
  const more = started.length - NAMES_SHOWN;
  return (
    <span className="tl-launched" data-testid="launched-subagents">
      {started.slice(0, NAMES_SHOWN).map((agent) => {
        const name = subagentLabel(agent);
        const tone = subagentLiveTone(agent);
        return (
          <span key={agent.session_id} className="tl-launched__agent">
            {summary.includes(name)
              ? <AgentLink sessionId={agent.session_id} label={`Open transcript: ${name}`}>Open transcript</AgentLink>
              : <AgentLink sessionId={agent.session_id}>{name}</AgentLink>}
            {tone === "failed" || tone === "cancelled" ? <span className={`tl-launched__${tone}`}> {tone}</span> : null}
          </span>
        );
      })}
      {more > 0 ? <button type="button" onClick={onShowAll}>{more} more</button> : null}
    </span>
  );
}
