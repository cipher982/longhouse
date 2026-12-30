/**
 * The moving parts of a live view of work: the thought on top that crossfades
 * to the next, and the calls ticking past under it. The main agent's window
 * (WorkWindow) and each subagent's branch (AgentBranches) are built from them.
 */
import { useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";
import type { Call, Said } from "@/shared/session/model/agentTail";

const SLIDE_MS = 320;
/** Each thought or update stays at least this long; the newest waiting one wins. */
const DWELL_MS = 1_800;
/** The fade-out of the last one, before the next fades in. */
const LEAVE_MS = 180;

/** `latest`, but each value stays at least DWELL_MS; meanwhile the newest waits. */
export function useDwell(latest: Said | null): Said | null {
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
export function useLeaving(shown: Said | null): Said | null {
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
export function naturalHeight(said: HTMLElement): number {
  return Array.from(said.children).reduce((sum, child) => {
    const style = getComputedStyle(child);
    return sum + (child as HTMLElement).offsetHeight + parseFloat(style.marginTop) + parseFloat(style.marginBottom);
  }, 0);
}

export function SaidLine({ said, state }: { said: Said; state: "shown" | "entering" | "leaving" }) {
  return (
    <span className={`tl-work-window__said tl-work-window__said--${said.kind} is-${state}`}>
      {said.title ? <span className="tl-work-window__title">{said.title}</span> : null}
      <span className={`tl-work-window__text${said.title ? " has-title" : ""}`}>{said.text}</span>
    </span>
  );
}

export function CallLine({ call, isNew, outcome = call.outcome }: { call: Call; isNew: boolean; outcome?: string | null }) {
  return (
    <span data-entry={call.key} title={call.target} className={`tl-work-window__call is-${call.tone}${isNew ? " is-new" : ""}`}>
      <span className="tl-work-window__dot" aria-hidden="true" />
      <span className="tl-work-window__icon" style={{ color: call.color }} aria-hidden="true">
        {call.icon}
      </span>
      {call.line.name ? <span className="tl-work-window__name">{call.line.name}</span> : null}
      {call.line.command ? <span className="tl-work-window__command">{call.line.command}</span> : null}
      {call.line.text ? <span className="tl-work-window__why">{call.line.text}</span> : null}
      {outcome ? <span className="tl-work-window__outcome">{outcome}</span> : null}
    </span>
  );
}

export function motionIsReduced(): boolean {
  return window.matchMedia?.("(prefers-reduced-motion: reduce)").matches ?? false;
}

/**
 * Calls enter at the bottom and push the rest up: the list starts where it was,
 * lowered by what arrived, and rises into place. `fresh` names what arrived.
 */
export function useRisingCalls(calls: readonly Call[]): { listRef: RefObject<HTMLSpanElement | null>; fresh: ReadonlySet<string> } {
  const listRef = useRef<HTMLSpanElement | null>(null);
  const seen = useRef<Set<string> | null>(null);
  const fresh = new Set(seen.current === null ? [] : calls.filter((c) => !seen.current!.has(c.key)).map((c) => c.key));
  const newest = calls.at(-1)?.key ?? "";
  useLayoutEffect(() => {
    const list = listRef.current;
    const added = seen.current === null ? [] : calls.filter((c) => !seen.current!.has(c.key));
    seen.current = new Set(calls.map((c) => c.key));
    if (!list || added.length === 0 || typeof list.animate !== "function" || motionIsReduced()) return;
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
  return { listRef, fresh };
}
