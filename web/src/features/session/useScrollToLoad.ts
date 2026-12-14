import { useCallback, useEffect, useRef, useState } from "react";

/** A load the hook started that has not shown up as `loading` yet counts as in flight this long. */
const PENDING_LOAD_MS = 5_000;
/** Loads in a row that brought nothing before the hook stops and offers a retry. */
const FAILED_LOADS_TO_STALL = 2;

/**
 * Loads older content before the reader reaches the top of a scroller.
 *
 * The next page starts loading while the reader is still `aheadScreens`
 * viewport heights below the top, so by the time they scroll there it has
 * usually drawn. The check reads the scroll position: on every scroll, and
 * again after each page lands (`contentKey` changes). A page that adds little
 * height (tool calls folded into one row) leaves the reader still near the top,
 * so the next one loads at once; an observer that fires only when a sentinel
 * crosses into view would wait for a scroll that never comes.
 *
 * The caller keeps the reader's row still while pages prepend above it.
 *
 * Returns `stalled` when loads keep bringing nothing (a failing read), with
 * `retry` to try again by hand. Stalling only stops the automatic loop: a wheel,
 * swipe or key pulling up near the top clears it and loads again.
 */
export function useScrollToLoad(options: {
  rootRef: React.RefObject<HTMLDivElement | null>;
  enabled: boolean;
  loading: boolean;
  onLoad: () => void;
  /** The loaded content's identity (its first row): it changes when a page lands. */
  contentKey: unknown;
  aheadScreens?: number;
}): { stalled: boolean; retry: () => void } {
  const { rootRef, enabled, loading, onLoad, contentKey, aheadScreens = 4 } = options;
  const [stalled, setStalled] = useState(false);
  const live = useRef({ enabled, loading, stalled, onLoad, aheadScreens });
  live.current = { enabled, loading, stalled, onLoad, aheadScreens };
  // The load this hook started: when, and the content it started from.
  const pendingRef = useRef<{ at: number; key: unknown } | null>(null);
  const failuresRef = useRef(0);
  const wasLoadingRef = useRef(loading);
  const contentKeyRef = useRef(contentKey);
  contentKeyRef.current = contentKey;

  const check = useCallback(() => {
    const { enabled: on, loading: busy, stalled: stuck, aheadScreens: ahead } = live.current;
    const root = rootRef.current;
    if (!on || busy || stuck || !root || root.clientHeight <= 0) return;
    const pending = pendingRef.current;
    if (pending && performance.now() - pending.at < PENDING_LOAD_MS) return;
    if (root.scrollTop > root.clientHeight * ahead) return;
    pendingRef.current = { at: performance.now(), key: contentKeyRef.current };
    live.current.onLoad();
  }, [rootRef]);

  // A load finished: count one that brought nothing, then look again, since a
  // short page can leave the reader near the top with no scroll to come.
  useEffect(() => {
    const finished = wasLoadingRef.current && !loading;
    wasLoadingRef.current = loading;
    if (loading) return;
    const pending = pendingRef.current;
    if (finished && pending) {
      pendingRef.current = null;
      if (pending.key === contentKey) {
        failuresRef.current += 1;
        if (failuresRef.current >= FAILED_LOADS_TO_STALL) {
          setStalled(true);
          return;
        }
      } else {
        failuresRef.current = 0;
      }
    } else if (pending && pending.key !== contentKey) {
      pendingRef.current = null;
      failuresRef.current = 0;
    }
    check();
  }, [loading, contentKey, enabled, check]);

  // Pulling up near the top always asks for more, even after a stall. At the
  // very top a wheel or swipe moves nothing, so no scroll event comes; these
  // gestures are the reader saying "older", and no one should have to click.
  const pullUp = useCallback(() => {
    const root = rootRef.current;
    if (!root || root.scrollTop > root.clientHeight) return;
    if (live.current.stalled) {
      failuresRef.current = 0;
      pendingRef.current = null;
      live.current.stalled = false;
      setStalled(false);
    }
    check();
  }, [rootRef, check]);

  useEffect(() => {
    const root = rootRef.current;
    if (!root || !enabled) return;
    let touchY: number | null = null;
    const onWheel = (event: WheelEvent) => {
      if (event.deltaY < 0) pullUp();
    };
    const onTouchStart = (event: TouchEvent) => {
      touchY = event.touches[0]?.clientY ?? null;
    };
    const onTouchMove = (event: TouchEvent) => {
      const y = event.touches[0]?.clientY;
      if (touchY !== null && y !== undefined && y > touchY) pullUp();
      touchY = y ?? touchY;
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "ArrowUp" || event.key === "PageUp" || event.key === "Home") pullUp();
    };
    root.addEventListener("scroll", check, { passive: true });
    root.addEventListener("wheel", onWheel, { passive: true });
    root.addEventListener("touchstart", onTouchStart, { passive: true });
    root.addEventListener("touchmove", onTouchMove, { passive: true });
    root.addEventListener("keydown", onKeyDown);
    return () => {
      root.removeEventListener("scroll", check);
      root.removeEventListener("wheel", onWheel);
      root.removeEventListener("touchstart", onTouchStart);
      root.removeEventListener("touchmove", onTouchMove);
      root.removeEventListener("keydown", onKeyDown);
    };
  }, [rootRef, enabled, check, pullUp]);

  const retry = useCallback(() => {
    failuresRef.current = 0;
    pendingRef.current = { at: performance.now(), key: contentKeyRef.current };
    setStalled(false);
    live.current.onLoad();
  }, []);

  return { stalled, retry };
}
