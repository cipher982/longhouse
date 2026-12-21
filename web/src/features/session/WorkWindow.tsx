import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useHeartbeat } from "@/shared/hooks/useHeartbeat";
import {
  getInteractionDisplayInfo,
  getToolIntentLabel,
  getToolSummary,
  getToolTargetText,
  isBareWithheldReasoning,
  isToolInteractionFailed,
  isToolInteractionRunning,
  isToolIntentAuthored,
  stretchCalls,
  timelineItemIdentity,
  type TimelineItem,
  type ToolInteraction,
  type WorkStretch,
} from "@/shared/session/model";
import { liveOutputTail } from "./RunningCallRow";
import { stripLegacyReasoningPrefix, thoughtProse } from "@/shared/session/model/thoughtProse";

/** Calls kept in the ticker: three in view and some to slide out. */
const CALLS_SHOWN = 6;
const SLIDE_MS = 320;
/** Each thought or update stays at least this long; the newest waiting one wins. */
const DWELL_MS = 1_800;
/** The fade-out of the last one, before the next fades in. */
const LEAVE_MS = 180;
/** Raw thinking longer than this shows its last sentences: where it is going. */
const LONG_THOUGHT = 400;
const TAIL_CHARS = 240;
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
/** What the running call prints, two lines under the calls. */
const OUTPUT_PX = 32;
const OUTPUT_GAP_PX = 5;

export interface Said {
  key: string;
  /** A thought is the model to itself (dim, italic). */
  kind: "thought";
  /** The bold title some models open a thought with. */
  title: string | null;
  text: string;
}

const sentences = (text: string) => text.split(/(?<=[.!?])\s+(?=[A-Z"“([])/).map((s) => s.trim()).filter(Boolean);

/** A thought as the window shows it: a title if it opens with one, and its newest sentences. */
export function saidOf(item: TimelineItem): Said | null {
  if (item.kind !== "reasoning") return null;
  if (isBareWithheldReasoning(item.event)) return null;
  let raw = stripLegacyReasoningPrefix(item.event.content_text || "").trim();
  let title: string | null = null;
  const heading = raw.match(/^\*\*([^*\n]{3,80})\*\*\s*/);
  if (heading) {
    title = heading[1].trim();
    raw = raw.slice(heading[0].length);
  }
  let text = thoughtProse(raw).replace(/\s+/g, " ").trim();
  if (text.length > LONG_THOUGHT) {
    const all = sentences(text);
    let tail = "";
    for (let i = all.length - 1; i >= 0 && tail.length + all[i].length < TAIL_CHARS; i--) tail = tail ? `${all[i]} ${tail}` : all[i];
    text = tail || `…${text.slice(-(TAIL_CHARS - 1)).replace(/^\S*\s+/, "")}`;
  }
  if (!text && !title) return null;
  return { key: timelineItemIdentity(item), kind: "thought", title, text };
}

interface Call {
  key: string;
  icon: string;
  color: string;
  name: string | null;
  text: string;
  /** The whole command or path, on hover. */
  target: string | undefined;
  tone: "ok" | "running" | "failed";
}

function callOf(interaction: ToolInteraction): Call {
  const info = getInteractionDisplayInfo(interaction);
  const intent = getToolIntentLabel(interaction);
  // An authored purpose names the step on its own; a built target keeps the tool's
  // name, except a command, which its `$` already names.
  const purpose = intent !== null && isToolIntentAuthored(interaction);
  return {
    key: `call:${interaction.key}`,
    icon: info.icon,
    color: info.color,
    name: purpose || info.icon === "$" ? null : info.displayName,
    text: intent ?? getToolSummary(interaction),
    target: getToolTargetText(interaction) ?? undefined,
    tone: isToolInteractionRunning(interaction) ? "running" : isToolInteractionFailed(interaction) ? "failed" : "ok",
  };
}

/** `latest`, but each value stays at least DWELL_MS; meanwhile the newest waits. */
function useDwell(latest: Said | null): Said | null {
  const [shown, setShown] = useState(latest);
  const since = useRef(0);
  useEffect(() => {
    if (latest?.key === shown?.key && latest?.text === shown?.text) return;
    const show = () => {
      since.current = Date.now();
      setShown(latest);
    };
    // The first one, and more text for the one on screen, show at once.
    const wait = !shown || latest?.key === shown.key ? 0 : since.current + DWELL_MS - Date.now();
    if (wait <= 0) {
      show();
      return;
    }
    const timer = window.setTimeout(show, wait);
    return () => window.clearTimeout(timer);
  }, [latest, shown]);
  return shown;
}

/** The one that just left, kept for its fade-out. */
function useLeaving(shown: Said | null): Said | null {
  const [leaving, setLeaving] = useState<Said | null>(null);
  const last = useRef(shown);
  useEffect(() => {
    const previous = last.current;
    last.current = shown;
    if (!previous || previous.key === shown?.key) return;
    setLeaving(previous);
    const timer = window.setTimeout(() => setLeaving(null), LEAVE_MS + 40);
    return () => window.clearTimeout(timer);
  }, [shown]);
  return leaving;
}

/** What a thought or update needs, whatever room the stage gives it now. */
function naturalHeight(said: HTMLElement): number {
  return Array.from(said.children).reduce((sum, child) => {
    const style = getComputedStyle(child);
    return sum + (child as HTMLElement).offsetHeight + parseFloat(style.marginTop) + parseFloat(style.marginBottom);
  }, 0);
}

function SaidLine({ said, state }: { said: Said; state: "shown" | "entering" | "leaving" }) {
  return (
    <span className={`tl-work-window__said tl-work-window__said--${said.kind} is-${state}`}>
      {said.title ? <span className="tl-work-window__title">{said.title}</span> : null}
      <span className={`tl-work-window__text${said.title ? " has-title" : ""}`}>{said.text}</span>
    </span>
  );
}

/**
 * The work at the end of the transcript, closed, in a box: on top the newest
 * thought or update, which crossfades to the next; under it the last three
 * calls ticking past, the running ones in amber, with the newest output of the
 * one that prints. This is the page's one place for what the agent is doing:
 * the composer's NOW line only names the state. The box is as tall as what it
 * has shown so far and never shrinks while the work runs: one call is one
 * line, and the stage opens over the calls when the agent first says
 * something. It grows at the end of the transcript, so nothing above it
 * moves. A click opens the row.
 */
export function WorkWindow({ stretch, onOpen, controls }: { stretch: WorkStretch; onOpen: () => void; controls: string }) {
  const latest = useMemo(() => {
    for (let i = stretch.items.length - 1; i >= 0; i--) {
      const said = saidOf(stretch.items[i]);
      if (said) return said;
    }
    return null;
  }, [stretch.items]);
  const { calls, output, runningAbove } = useMemo(() => {
    const all = stretchCalls(stretch.items);
    const running = all.filter(isToolInteractionRunning);
    const inView = new Set(all.slice(-CALL_LINES));
    return {
      calls: all.slice(-CALLS_SHOWN).map(callOf),
      output: running.map(liveOutputTail).filter((tail) => tail !== null).at(-1) ?? null,
      runningAbove: running.filter((call) => !inView.has(call)).length,
    };
  }, [stretch.items]);
  const shown = useDwell(latest);
  const leaving = useLeaving(shown);
  const firstShown = useRef(shown?.key ?? null);

  const boxRef = useRef<HTMLButtonElement | null>(null);
  const grown = useRef(0);
  const listRef = useRef<HTMLSpanElement | null>(null);
  const seen = useRef<Set<string> | null>(null);
  const fresh = seen.current === null ? new Set<string>() : new Set(calls.filter((c) => !seen.current!.has(c.key)).map((c) => c.key));
  const newest = calls.at(-1)?.key ?? "";
  useHeartbeat(calls.some((call) => call.tone === "running"));

  // Calls enter at the bottom and push the rest up: start the list where it
  // was, lowered by what arrived, and let it rise into place.
  useLayoutEffect(() => {
    const list = listRef.current;
    const added = seen.current === null ? [] : calls.filter((c) => !seen.current!.has(c.key));
    seen.current = new Set(calls.map((c) => c.key));
    if (!list || added.length === 0 || typeof list.animate !== "function") return;
    if (window.matchMedia?.("(prefers-reduced-motion: reduce)").matches) return;
    const nodes = added
      .map((c) => list.querySelector<HTMLElement>(`[data-entry="${CSS.escape(c.key)}"]`))
      .filter((node): node is HTMLElement => Boolean(node));
    const gap = parseFloat(getComputedStyle(list).rowGap) || 0;
    const rise = Math.min(
      nodes.reduce((sum, node) => sum + node.offsetHeight + gap, 0),
      list.parentElement?.clientHeight ?? Infinity,
    );
    if (rise <= 0) return;
    list.getAnimations().forEach((animation) => animation.cancel());
    list.animate([{ transform: `translateY(${rise}px)` }, { transform: "translateY(0)" }], {
      duration: SLIDE_MS,
      easing: "cubic-bezier(0.2, 0.8, 0.2, 1)",
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps -- the newest call is the ticker's identity
  }, [newest]);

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
    const bottom = (ticker > 0 ? PAD_PX : STAGE_TOP_PX) + (output ? OUTPUT_GAP_PX + OUTPUT_PX : 0);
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
            <span
              key={call.key}
              data-entry={call.key}
              title={call.target}
              className={`tl-work-window__call is-${call.tone}${fresh.has(call.key) ? " is-new" : ""}`}
            >
              <span className="tl-work-window__dot" aria-hidden="true" />
              <span className="tl-work-window__icon" style={{ color: call.color }} aria-hidden="true">
                {call.icon}
              </span>
              {call.name ? <span className="tl-work-window__name">{call.name}</span> : null}
              <span className="tl-work-window__target">{call.text}</span>
              {runningAbove > 0 && call.key === newest ? (
                <span className="tl-work-window__more" data-testid="session-work-more">
                  +{runningAbove} more running
                </span>
              ) : null}
            </span>
          ))}
        </span>
      </span>
      {output ? (
        <span className="tl-work-window__output" data-testid="session-work-output">
          {output}
        </span>
      ) : null}
    </button>
  );
}
