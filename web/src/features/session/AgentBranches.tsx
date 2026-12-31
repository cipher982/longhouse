import { useEffect, useLayoutEffect, useReducer, useRef, type CSSProperties, type RefObject } from "react";
import { formatTurnDuration } from "@/shared/session/model";
import { useHeartbeat } from "@/shared/hooks/useHeartbeat";
import { useMediaQuery } from "@/shared/hooks/useMediaQuery";
import { useWallClock } from "@/shared/hooks/useWallClock";
import { useWindowActivity } from "@/shared/hooks/useWindowActivity";
import { instantMs, serverTimeMs } from "@/shared/lib/dateUtils";
import { REACH_PX, settleAgentList, type ListRoom } from "@/shared/transcript/agentListRoom";
import { NO_TAIL, type AgentTail, type TailCall } from "@/shared/session/model/agentTail";
import { advanceWave, agentState, agentStep, agentWords, hiddenWords, isActiveWorker, ROWS_SHOWN, tailState, type AgentWave } from "@/shared/session/model/agentWave";
import { formatElapsedClock } from "./sessionHeaderState";
import { AgentLink, LONGEST_RUN_S } from "./SubagentRows";
import type { RosterWorker } from "./subagentRoster";
import { useAgentTail } from "./useAgentTail";
import { CallLine, motionIsReduced, naturalHeight, SaidLine, useDwell, useLeaving, useRisingCalls } from "./workTicker";
import "./agent-branches.css";

/** A tail's geometry, in px as the CSS draws it. */
const TAIL_PX = 105;
const PHONE_TAIL_PX = 84;
const THOUGHT_PX = 39;
const STAGE_GAP_PX = 6;
const CALL_PX = 18;
const CALL_GAP_PX = 3;
const SPARK_MS = 520;


/** A new call runs once along the branch, from the rail to its agent. */
function useSpark(newestCall: string | undefined): RefObject<HTMLElement | null> {
  const ref = useRef<HTMLElement | null>(null);
  const previous = useRef(newestCall);
  useEffect(() => {
    const isNew = previous.current !== undefined && previous.current !== newestCall;
    previous.current = newestCall;
    const spark = ref.current;
    if (!isNew || !spark || typeof spark.animate !== "function" || motionIsReduced()) return;
    spark.animate(
      [
        { transform: "translateX(0)", opacity: 0 },
        { opacity: 1, offset: 0.2 },
        { transform: "translateX(var(--branch-reach))", opacity: 0 },
      ],
      { duration: SPARK_MS, easing: "cubic-bezier(0.3, 0, 0.3, 1)" },
    );
  }, [newestCall]);
  return ref;
}

/**
 * What the agent thinks over the calls it makes, at one height: the thought
 * takes the lines it needs and the calls the rest. The answer takes their place
 * when it is back. It grows to the tallest it has needed and never shrinks by
 * itself: `AgentBranches` takes its height back.
 */
function Tail({ tail, isActive, isClosing, nowMs }: { tail: AgentTail; isActive: boolean; isClosing: boolean; nowMs: number }) {
  const most = useMediaQuery("(max-width: 640px)") ? PHONE_TAIL_PX : TAIL_PX;
  const shown = useDwell(isActive ? tail.said : (tail.report ?? tail.said));
  const leaving = useLeaving(shown);
  const firstShown = useRef(shown?.key ?? null);
  const { listRef, fresh } = useRisingCalls(tail.calls);
  const boxRef = useRef<HTMLSpanElement | null>(null);
  const grown = useRef(0);
  useLayoutEffect(() => {
    const box = boxRef.current;
    if (!box) return;
    const said = box.querySelector<HTMLElement>(".tl-work-window__said:not(.is-leaving)");
    const stage = said ? Math.min(isActive ? THOUGHT_PX : most, Math.ceil(naturalHeight(said))) : 0;
    const calls = tail.calls.length * (CALL_PX + CALL_GAP_PX) - CALL_GAP_PX;
    const top = stage > 0 ? stage + STAGE_GAP_PX : 0;
    box.style.setProperty("--stage-h", `${stage}px`);
    box.style.setProperty("--ticker-top", `${top}px`);
    if (!isClosing) {
      grown.current = Math.max(grown.current, Math.min(most, Math.max(stage, calls > 0 ? top + calls : 0)));
      box.style.height = `${grown.current}px`;
    }
    box.dataset.full = String(calls > grown.current - top + 0.5);
  });
  const outcomeOf = (call: TailCall): string | null => {
    if (call.tone !== "running") return call.outcome;
    const seconds = (serverTimeMs(nowMs) - call.startedMs) / 1_000;
    return isActive && seconds >= 1 && seconds <= LONGEST_RUN_S ? formatElapsedClock(seconds) : null;
  };
  return (
    <span ref={boxRef} className="tl-branch__tail" data-tail data-testid="subagent-tail" aria-hidden="true">
      {shown ? (
        <span className="tl-branch__stage">
          {leaving ? <SaidLine key={`leaving:${leaving.key}`} said={leaving} state="leaving" /> : null}
          <SaidLine key={shown.key} said={shown} state={shown.key === firstShown.current ? "shown" : "entering"} />
        </span>
      ) : null}
      <span className="tl-branch__ticker">
        <span ref={listRef} className="tl-work-window__list">
          {tail.calls.map((call) => (
            <CallLine key={call.key} call={isActive ? call : { ...call, tone: "ok" }} isNew={fresh.has(call.key)} outcome={outcomeOf(call)} />
          ))}
        </span>
      </span>
    </span>
  );
}

interface BranchProps {
  worker: RosterWorker;
  nowMs: number;
  wave: AgentWave;
}

function Branch({ worker, nowMs, wave, tail }: BranchProps & { tail: AgentTail }) {
  const isActive = isActiveWorker(worker);
  const state = agentState(worker, Boolean(worker.calls || worker.step || tail.calls.length > 0 || tail.said));
  const words = agentWords(worker, state);
  // Until its transcript arrives, what the provider reports of it is all there is.
  const hasTail = Boolean(tail.said || tail.report || tail.calls.length > 0);
  const wasDrawn = useRef(false);
  const { isOpen, isClosing } = tailState(wave, worker, wasDrawn.current);
  useEffect(() => {
    // Closed, a tail loses its height, and the next one starts from nothing.
    wasDrawn.current = isOpen && (hasTail || wasDrawn.current);
  }, [isOpen, hasTail]);
  const step = isOpen && hasTail ? null : agentStep(worker, tail);
  const startedMs = instantMs(worker.startedAt);
  const seconds = Number.isFinite(startedMs) ? Math.max(0, (serverTimeMs(nowMs) - startedMs) / 1_000) : Infinity;
  const clock = isActive
    ? seconds <= LONGEST_RUN_S ? formatElapsedClock(seconds) : null
    : worker.durationMs ? formatTurnDuration(worker.durationMs) : null;
  const sparkRef = useSpark(tail.calls.at(-1)?.key);
  const content = (
    <>
      <span className="tl-branch__head">
        <span className="tl-branch__dot" aria-hidden="true">
          <i className="tl-branch__halo" />
          <i className="tl-branch__pip" />
          {state === "done" ? <svg viewBox="0 0 14 14"><path d="M3 7.4 5.9 10.2 11 4.4" /></svg> : null}
          {state === "failed" || state === "cancelled" ? <svg viewBox="0 0 14 14"><path d="M4 4l6 6M10 4l-6 6" /></svg> : null}
        </span>
        <span className="tl-branch__name">{worker.title}</span>
        {/* A line says what it does; with nothing to say of that, its state. */}
        {words && !(step && isActive) ? <span className="tl-branch__state">{words}</span> : null}
        {!words ? <span className="sr-only">{state}</span> : null}
        {step ? <span className="tl-branch__step">{step}</span> : null}
        <span className="tl-branch__meta">
          {worker.calls ? <span className="tl-branch__calls">{worker.calls} {worker.calls === 1 ? "call" : "calls"}</span> : null}
          {clock ? <span className="tl-branch__clock">{clock}</span> : null}
        </span>
      </span>
      {isOpen ? <Tail tail={tail} isActive={isActive} isClosing={isClosing} nowMs={nowMs} /> : null}
    </>
  );
  return (
    <li
      className="tl-branch"
      data-key={worker.key}
      data-state={state}
      data-open={isOpen || undefined}
      data-closing={isClosing || undefined}
      data-testid="subagent-row"
      style={{ "--depth": Math.min(4, worker.depth) } as CSSProperties}
    >
      <i ref={sparkRef} className="tl-branch__spark" aria-hidden="true" />
      {worker.sessionId
        ? <AgentLink className="tl-branch__link" sessionId={worker.sessionId}>{content}</AgentLink>
        : <span className="tl-branch__link" title="Its transcript has not arrived">{content}</span>}
    </li>
  );
}

function FollowedBranch({ sessionId, ...props }: BranchProps & { sessionId: string }) {
  return <Branch {...props} tail={useAgentTail(sessionId, props.worker.lastActivityAt)} />;
}

/**
 * The agents a turn started, each on its own branch off the rail with what it
 * thinks and does right now. One that is back shows its answer in its tail's
 * place, and its room goes to what the transcript adds above (agentListRoom.ts).
 */
export function AgentBranches({ workers, turnStartMs, isAtRest, stoppedAtMs }: {
  workers: readonly RosterWorker[];
  turnStartMs: number | null;
  /** The agent that started them has no step of its own. */
  isAtRest: boolean;
  /** The machine's last word, once it is out of reach: no clock runs past it. */
  stoppedAtMs: number | null;
}) {
  const [, redraw] = useReducer((count: number) => count + 1, 0);
  const waveRef = useRef<AgentWave | null>(null);
  const listRef = useRef<HTMLUListElement | null>(null);
  /** Where the list stood when it was last drawn: how much is above it, and its own height. */
  const drawn = useRef<ListRoom | null>(null);
  const { wave, listed, working } = advanceWave(waveRef.current, workers, turnStartMs, isAtRest);
  waveRef.current = wave;
  const isOver = working === 0;

  const interval = useWindowActivity() === "ambient" ? 15_000 : 1_000;
  const wallMs = Math.max(Date.now(), useWallClock(stoppedAtMs === null && working > 0, interval));
  useHeartbeat(stoppedAtMs === null && working > 0);

  // The rail ends at the live line; from there each branch draws its own.
  const showRail = (pane: HTMLElement, height: number) => pane.style.setProperty("--branches-height", `${Math.max(0, height - REACH_PX)}px`);

  // Runs after every commit, the transcript's own rows among them, and before the paint.
  useLayoutEffect(() => {
    const list = listRef.current;
    const pane = list?.closest<HTMLElement>(".timeline-pane__rows");
    if (!list || !pane || !wave) {
      drawn.current = null;
      return;
    }
    const { room, closed, isGone } = settleAgentList(list, pane, drawn.current, {
      spare: parseFloat(list.closest<HTMLElement>(".tl-live")?.style.marginTop ?? "") || 0,
      view: list.closest(".timeline-pane__list")?.clientHeight ?? 0,
      isOver,
      hasRested: wave.hasRested,
    });
    drawn.current = room;
    showRail(pane, room.height);
    for (const key of closed) wave.closed.add(key);
    if (isGone) waveRef.current = null;
    if (isGone || closed.length > 0) redraw();
  });

  // A tail grows by its own reads, between two commits of this list.
  useEffect(() => {
    const list = listRef.current;
    const pane = list?.closest<HTMLElement>(".timeline-pane__rows");
    if (!list || !pane || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(() => {
      const height = list.offsetHeight;
      if (!drawn.current || height <= drawn.current.height) return;
      drawn.current = { ...drawn.current, height };
      list.style.minHeight = `${height}px`;
      showRail(pane, height);
    });
    observer.observe(list);
    return () => observer.disconnect();
  }, [wave]);

  // Out of sight, its height is no one's to hold.
  useEffect(() => {
    const list = listRef.current;
    if (!list || typeof IntersectionObserver === "undefined") return;
    const observer = new IntersectionObserver(([entry]) => {
      const current = waveRef.current;
      if (entry.isIntersecting || !current) return;
      if (list.dataset.over) waveRef.current = null;
      else for (const row of list.querySelectorAll<HTMLElement>("[data-closing]")) current.closed.add(row.dataset.key!);
      drawn.current = null;
      redraw();
    });
    observer.observe(list);
    return () => observer.disconnect();
  }, [wave]);

  if (!wave) return null;
  const nowMs = stoppedAtMs ?? wallMs;
  const byKey = new Map(listed.map((worker) => [worker.key, worker] as const));
  const more = hiddenWords(wave, listed);
  return (
    <ul ref={listRef} className="tl-branches" data-over={isOver || undefined} data-rested={wave.hasRested || undefined} aria-hidden={wave.hasRested || undefined} aria-label="Subagents at work" data-testid="subagent-rows">
      {wave.rows.map((key, index) => {
        const worker = byKey.get(key)!;
        const props = { worker, nowMs, wave };
        // A row past the first few is shown on request, and only says its state.
        const isFollowed = index < ROWS_SHOWN + 1 && (isActiveWorker(worker) || wave.opened.has(key));
        return worker.sessionId && isFollowed
          ? <FollowedBranch key={key} {...props} sessionId={worker.sessionId} />
          : <Branch key={key} {...props} tail={NO_TAIL} />;
      })}
      {more ? (
        <li className="tl-branch tl-branch--more">
          <button type="button" className="tl-branch__link" onClick={() => { wave.showsAll = true; redraw(); }}>
            <span className="tl-branch__head">{more}</span>
          </button>
        </li>
      ) : null}
    </ul>
  );
}
