import { useLayoutEffect, useMemo, useRef } from "react";
import { useHeartbeat } from "@/shared/hooks/useHeartbeat";
import { stretchCalls, type WorkStretch } from "@/shared/session/model";
import { callOf, saidOf } from "@/shared/session/model/agentTail";
import { CallLine, naturalHeight, SaidLine, useDwell, useLeaving, useRisingCalls } from "./workTicker";

/** Calls kept in the ticker: three in view and some to slide out. */
const CALLS_SHOWN = 6;
/** The box's geometry, in px as the CSS draws it: call lines in view, their
 * height and gap, the padding, and the stage over them at its tallest. */
const CALL_LINES = 3;
const LINE_PX = 18;
const GAP_PX = 3;
const PAD_PX = 9;
const STAGE_TOP_PX = 10;
const STAGE_GAP_PX = 15;
const STAGE_MAX_PX = 59;
const BORDER_PX = 1;

/**
 * The work at the end of the transcript, closed, in a box: on top the newest
 * thought or update, which crossfades to the next; under it the last three
 * calls ticking past. What runs right now is not here but on the line under it
 * (LiveLine); a call enters when it returns. One whose command still runs in the
 * background stays in amber. The box is as tall as what it has shown so far and never shrinks while the work runs: one call is one
 * line, and the stage opens over the calls when the agent first says
 * something. It grows at the end of the transcript, so nothing above it
 * moves. A click opens the row.
 */
export function WorkWindow({
  stretch,
  background,
  onOpen,
  controls,
}: {
  stretch: WorkStretch;
  /** Calls whose command still runs in the background, by key. */
  background: ReadonlySet<string>;
  onOpen: () => void;
  controls: string;
}) {
  const latest = useMemo(() => {
    for (let i = stretch.items.length - 1; i >= 0; i--) {
      const said = saidOf(stretch.items[i]);
      if (said) return said;
    }
    return null;
  }, [stretch.items]);
  const calls = useMemo(
    () => stretchCalls(stretch.items).slice(-CALLS_SHOWN).map((call) => callOf(call, background.has(call.key))),
    [stretch.items, background],
  );
  const shown = useDwell(latest);
  const leaving = useLeaving(shown);
  const firstShown = useRef(shown?.key ?? null);

  const boxRef = useRef<HTMLButtonElement | null>(null);
  const grown = useRef(0);
  const { listRef, fresh } = useRisingCalls(calls);
  useHeartbeat(calls.some((call) => call.tone === "running"));

  // The stage fits the thought or update on screen, and the calls take the
  // room under it: a short line shows more calls, not a gap. The box grows to
  // the tallest it has needed and never shrinks while the work runs.
  useLayoutEffect(() => {
    const box = boxRef.current;
    if (!box) return;
    const said = box.querySelector<HTMLElement>(".tl-work-window__said:not(.is-leaving)");
    const stage = said ? Math.min(STAGE_MAX_PX, Math.ceil(naturalHeight(said))) : 0;
    const lines = Math.min(calls.length, CALL_LINES);
    const ticker = lines > 0 ? lines * LINE_PX + (lines - 1) * GAP_PX : 0;
    const top = stage > 0 ? STAGE_TOP_PX + stage + (ticker > 0 ? STAGE_GAP_PX : 0) : PAD_PX;
    const bottom = ticker > 0 ? PAD_PX : STAGE_TOP_PX;
    const height = Math.max(grown.current, top + ticker + bottom + 2 * BORDER_PX);
    grown.current = height;
    box.style.height = `${height}px`;
    box.style.setProperty("--stage-h", `${stage}px`);
    box.style.setProperty("--ticker-top", `${top}px`);
    box.style.setProperty("--ticker-bottom", `${bottom}px`);
    // The calls stack under the stage while they fit; past that the newest
    // holds the bottom and the oldest leave at the top.
    const room = height - 2 * BORDER_PX - top - bottom;
    box.dataset.full = String((listRef.current?.scrollHeight ?? 0) > room + 0.5);
  });

  if (!shown && calls.length === 0) return null;
  return (
    <button
      ref={boxRef}
      type="button"
      className={`tl-work-window${shown ? " has-said" : ""}${calls.length > 0 ? " has-calls" : ""}`}
      data-testid="session-work-window"
      aria-label="Show all of this work"
      aria-controls={controls}
      onClick={onOpen}
    >
      {shown ? (
        <span className="tl-work-window__stage" data-testid="session-work-said">
          {leaving ? <SaidLine key={`leaving:${leaving.key}`} said={leaving} state="leaving" /> : null}
          <SaidLine key={shown.key} said={shown} state={shown.key === firstShown.current ? "shown" : "entering"} />
        </span>
      ) : null}
      {shown && calls.length > 0 ? <span className="tl-work-window__rule" aria-hidden="true" /> : null}
      <span className="tl-work-window__ticker">
        <span ref={listRef} className="tl-work-window__list">
          {calls.map((call) => (
            <CallLine key={call.key} call={call} isNew={fresh.has(call.key)} />
          ))}
        </span>
      </span>
    </button>
  );
}
