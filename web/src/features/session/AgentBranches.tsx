import { useEffect, useLayoutEffect, useMemo, useReducer, useRef, type CSSProperties, type RefObject } from "react";
import { formatTurnDuration } from "@/shared/session/model";
import { useHeartbeat } from "@/shared/hooks/useHeartbeat";
import { useMediaQuery } from "@/shared/hooks/useMediaQuery";
import { useWallClock } from "@/shared/hooks/useWallClock";
import { useWindowActivity } from "@/shared/hooks/useWindowActivity";
import { instantMs, serverTimeMs } from "@/shared/lib/dateUtils";
import { mostHeld } from "@/shared/transcript/heldSpace";
import { formatElapsedClock } from "./sessionHeaderState";
import { AgentLink, LONGEST_RUN_S } from "./SubagentRows";
import { inLaunchOrder, isActiveWorker, isBackThisTurn, pickRows, waitWords, type Worker } from "./subagentRoster";
import { useAgentTail, type AgentTail, type TailCall } from "./agentTail";
import { CallLine, motionIsReduced, naturalHeight, SaidLine, useDwell, useLeaving, useRisingCalls } from "./workTicker";
import "./agent-branches.css";

/** With more agents at work than this, each gets one line and no tail. */
const TAILS_SHOWN = 3;
/** A wide fan-out may not push the conversation off the screen. */
const ROWS_SHOWN = 6;
/** The first elbow reaches this far up beside the live line, inside the list's own box. */
const REACH_PX = 14;
/** A tail's geometry, in px as the CSS draws it. */
const TAIL_PX = 105;
const PHONE_TAIL_PX = 84;
const THOUGHT_PX = 39;
const STAGE_GAP_PX = 6;
const CALL_PX = 18;
const CALL_GAP_PX = 3;
const SPARK_MS = 520;

const NO_TAIL: AgentTail = { said: null, calls: [], report: null };

function stateOf(worker: Worker, hasBegun: boolean): string {
  switch (worker.status) {
    case "running": {
      // Its own command runs on: that is work. A timer is not.
      const kinds = Object.keys(worker.waitingOn ?? {});
      if (kinds.length > 0 && kinds.every((kind) => kind === "timer")) return "waiting";
      return hasBegun ? "working" : "starting";
    }
    case "queued": case "idle": return "starting";
    default: return worker.status;
  }
}

function wordsFor(worker: Worker, state: string): string | null {
  switch (state) {
    case "working": return waitWords(worker.waitingOn);
    case "waiting": return waitWords(worker.waitingOn) ?? "waiting";
    case "starting": return worker.status === "queued" ? "queued" : "starting";
    case "done": return "reported back";
    case "cancelled": return "stopped";
    case "unknown": return "no recent update";
    default: return state;
  }
}

/** What it does right now, in one line. */
function stepOf(worker: Worker, tail: AgentTail): string | null {
  if (!isActiveWorker(worker)) return tail.report?.text ?? worker.lastWords ?? null;
  const call = tail.calls.at(-1);
  return (call && (call.line.text ?? call.line.command ?? call.line.name)) || worker.step || tail.said?.text || null;
}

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
    <span ref={boxRef} className="tl-branch__tail" data-testid="subagent-tail" aria-hidden="true">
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
  worker: Worker;
  nowMs: number;
  /** Shows its tail, not only its line. */
  isOpen: boolean;
  /** Its tail is open only until the transcript needs the room. */
  isClosing: boolean;
}

function Branch({ worker, nowMs, isOpen, isClosing, tail }: BranchProps & { tail: AgentTail }) {
  const isActive = isActiveWorker(worker);
  const state = stateOf(worker, Boolean(worker.calls || worker.step || tail.calls.length > 0 || tail.said));
  const words = wordsFor(worker, state);
  // Until its transcript arrives, what the provider reports of it is all there is.
  const hasTail = Boolean(tail.said || tail.report || tail.calls.length > 0);
  const step = isOpen && hasTail ? null : stepOf(worker, tail);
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

/** What its rows take, whatever height the list keeps. */
function rowsHeight(list: HTMLElement): number {
  const last = list.lastElementChild as HTMLElement | null;
  return last ? last.offsetTop + last.offsetHeight - list.offsetTop : 0;
}

/** What the list remembers from the first agent at work until it is gone. */
interface Wave {
  /** Every agent it has listed. */
  listed: Set<string>;
  /** Those whose tail it opened, and of these the ones it closed again. */
  opened: Set<string>;
  closed: Set<string>;
  /** Once a crowd, one to its end: tails never open and close with the count. */
  isCrowd: boolean;
  rows: string[];
  showsAll: boolean;
  /** All are back and the agent that started them rests: only their room is left. */
  hasRested: boolean;
}

/**
 * The agents a turn started, each on its own branch off the rail with what it
 * thinks and does right now.
 *
 * It ends the transcript, so it never gives height back by itself: that would
 * drop every line under a reader pinned to the bottom. An agent that is back
 * shows its answer in its tail's place, and that room, then the whole list's,
 * goes to whatever the transcript adds above, px for px. Once the agent rests,
 * the last word is its own: the rows fade, and what is left of their room
 * counts as space the page holds (heldSpace.ts).
 */
export function AgentBranches({ workers, turnStartMs, isAtRest, stoppedAtMs }: {
  workers: readonly Worker[];
  turnStartMs: number | null;
  /** The agent that started them has no step of its own. */
  isAtRest: boolean;
  /** The machine's last word, once it is out of reach: no clock runs past it. */
  stoppedAtMs: number | null;
}) {
  const [, redraw] = useReducer((count: number) => count + 1, 0);
  const waveRef = useRef<Wave | null>(null);
  const listRef = useRef<HTMLUListElement | null>(null);
  /** Where the list stood when it was last drawn: how much is above it, and its own height. */
  const drawn = useRef<{ above: number; height: number } | null>(null);
  const ordered = useMemo(() => inLaunchOrder(workers), [workers]);
  const working = ordered.filter(isActiveWorker).length;
  if (working > 0 && (!waveRef.current || waveRef.current.hasRested)) {
    waveRef.current = { listed: new Set(), opened: new Set(), closed: new Set(), isCrowd: false, rows: [], showsAll: false, hasRested: false };
  }
  const wave = waveRef.current;
  if (wave && working === 0 && isAtRest) wave.hasRested = true;

  const interval = useWindowActivity() === "ambient" ? 15_000 : 1_000;
  const wallMs = Math.max(Date.now(), useWallClock(stoppedAtMs === null && working > 0, interval));
  useHeartbeat(stoppedAtMs === null && working > 0);

  const listed: Worker[] = [];
  if (wave) {
    wave.isCrowd ||= working > TAILS_SHOWN;
    for (const worker of ordered) {
      const isActive = isActiveWorker(worker);
      if (isActive || (working > 0 && isBackThisTurn(worker, turnStartMs))) wave.listed.add(worker.key);
      if (!wave.listed.has(worker.key)) continue;
      listed.push(worker);
      if (!isActive || wave.isCrowd) continue;
      wave.opened.add(worker.key);
      wave.closed.delete(worker.key);
    }
    wave.rows = pickRows(wave.rows, listed, wave.showsAll || listed.length <= ROWS_SHOWN + 1 ? listed.length : ROWS_SHOWN);
  }
  const isOver = working === 0;
  const isClosing = (worker: Worker) => wave!.opened.has(worker.key) && !wave!.closed.has(worker.key) && (wave!.isCrowd || !isActiveWorker(worker));

  const keep = (list: HTMLElement, pane: HTMLElement, now: { above: number; height: number }) => {
    drawn.current = now;
    list.style.minHeight = `${now.height}px`;
    // The rail ends at the live line; from there each branch draws its own.
    pane.style.setProperty("--branches-height", `${Math.max(0, now.height - REACH_PX)}px`);
  };

  // Runs after every commit, the transcript's own rows among them, and before
  // the paint: the list ends no higher than it did, and what the transcript
  // added above it is taken out of the room it no longer needs. It keeps its
  // drawn height until then: were the page shorter for even one reading of the
  // layout, the browser would scroll it.
  useLayoutEffect(() => {
    const list = listRef.current;
    const pane = list?.closest<HTMLElement>(".timeline-pane__rows");
    if (!list || !pane || !wave) {
      drawn.current = null;
      return;
    }
    // The space the pane holds over the live line (heldSpace.ts) is its own to give back.
    const spare = parseFloat(list.closest<HTMLElement>(".tl-live")?.style.marginTop ?? "") || 0;
    const above = pane.offsetHeight - list.offsetHeight - spare;
    const was = drawn.current;
    let height = was ? Math.max(0, Math.min(was.height, was.above + was.height - above)) : 0;
    if (isOver) {
      if (wave.hasRested) height = Math.min(height, Math.max(0, mostHeld(list.closest(".timeline-pane__list")?.clientHeight ?? 0) - spare) + REACH_PX);
      if (height <= REACH_PX) {
        waveRef.current = null;
        redraw();
      }
    } else {
      let extra = rowsHeight(list) - height;
      for (const tail of was ? list.querySelectorAll<HTMLElement>("[data-closing] .tl-branch__tail") : []) {
        if (extra <= 0) break;
        const full = tail.offsetHeight;
        const left = Math.max(0, full - extra);
        tail.style.height = `${left}px`;
        extra -= full - left;
        if (left > 0) break;
        wave.closed.add(tail.closest<HTMLElement>("[data-key]")!.dataset.key!);
        redraw();
      }
      height = Math.max(height, rowsHeight(list));
    }
    list.style.height = isOver ? `${height}px` : "";
    keep(list, pane, { above, height });
  });

  // A tail grows by its own reads, between two commits of this list.
  useEffect(() => {
    const list = listRef.current;
    const pane = list?.closest<HTMLElement>(".timeline-pane__rows");
    if (!list || !pane || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(() => {
      if (drawn.current && list.offsetHeight > drawn.current.height) keep(list, pane, { ...drawn.current, height: list.offsetHeight });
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
  const hidden = listed.filter((worker) => !wave.rows.includes(worker.key));
  const hiddenWorking = hidden.filter(isActiveWorker).length;
  const more = [
    hiddenWorking > 0 ? `${hiddenWorking} more working` : null,
    hidden.length > hiddenWorking ? `${hidden.length - hiddenWorking} reported back` : null,
  ].filter(Boolean).join(" · ");
  return (
    <ul ref={listRef} className="tl-branches" data-over={isOver || undefined} data-rested={wave.hasRested || undefined} aria-hidden={wave.hasRested || undefined} aria-label="Subagents at work" data-testid="subagent-rows">
      {wave.rows.map((key, index) => {
        const worker = byKey.get(key)!;
        const isOpen = wave.opened.has(key) && !wave.closed.has(key);
        const props = { worker, nowMs, isOpen, isClosing: isClosing(worker) };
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
