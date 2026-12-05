import { useEffect } from "react";
import { getWindowActivity, subscribeWindowActivity } from "./useWindowActivity";

/**
 * One shared beat for every "working" indicator, in place of one endless CSS
 * animation each.
 *
 * An endless CSS animation makes Chrome draw a frame every vsync for as long
 * as it runs, which also holds a ProMotion panel at 60-120 Hz instead of
 * letting it idle near 10 Hz. A `transform` animation is worse: while any
 * IntersectionObserver is live (the transcript has one), Chrome also runs a
 * main-thread frame every vsync. A timer that flips an attribute draws one
 * frame per flip and lets the page rest in between. On the running-session
 * fixture that took Chrome from 60 frames/s to about 1.
 *
 * While anything subscribes, the window is focused and motion is allowed,
 * this sets `<html data-beat="0".."7" data-pulse="lit"|"dim">` and advances
 * them every BEAT_MS. CSS dims indicators on `data-pulse="dim"` (a one-second
 * on, one-second off blink) and steps the ledger glyph through eight
 * positions on `data-beat`. Otherwise both attributes are removed and every
 * indicator shows its steady, lit state.
 */
export const BEAT_MS = 1_000;
const BEAT_STEPS = 8;
const REDUCED_MOTION_QUERY = "(prefers-reduced-motion: reduce)";

let subscribers = 0;
let step = 0;
let timer: number | null = null;
let stopWatching: (() => void) | null = null;

function motionAllowed(): boolean {
  if (getWindowActivity() !== "focused") return false;
  return !(typeof window.matchMedia === "function" && window.matchMedia(REDUCED_MOTION_QUERY).matches);
}

function writeBeat(): void {
  const root = document.documentElement;
  root.dataset.beat = String(step);
  root.dataset.pulse = step % 2 === 0 ? "lit" : "dim";
}

function sync(): void {
  const run = subscribers > 0 && motionAllowed();
  if (run && timer === null) {
    // Every run starts lit, with the ledger arc at rest.
    step = 0;
    writeBeat();
    timer = window.setInterval(() => {
      step = (step + 1) % BEAT_STEPS;
      writeBeat();
    }, BEAT_MS);
  } else if (!run && timer !== null) {
    window.clearInterval(timer);
    timer = null;
    delete document.documentElement.dataset.beat;
    delete document.documentElement.dataset.pulse;
  }
}

function watch(): () => void {
  const unsubscribeActivity = subscribeWindowActivity(sync);
  const media = typeof window.matchMedia === "function" ? window.matchMedia(REDUCED_MOTION_QUERY) : null;
  media?.addEventListener("change", sync);
  return () => {
    unsubscribeActivity();
    media?.removeEventListener("change", sync);
  };
}

function subscribe(): () => void {
  subscribers += 1;
  if (subscribers === 1) stopWatching = watch();
  sync();
  return () => {
    subscribers -= 1;
    if (subscribers === 0) {
      stopWatching?.();
      stopWatching = null;
    }
    sync();
  };
}

/** Keep the shared beat running while `active` (an indicator shows work). */
export function useHeartbeat(active: boolean): void {
  useEffect(() => {
    if (!active || typeof window === "undefined") return;
    return subscribe();
  }, [active]);
}
