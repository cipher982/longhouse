import { useEffect, type RefObject } from "react";

/** Between a menu and what it hangs from. */
const GAP = 8;
/** Between a menu and the edge of the pane it opens in. */
const EDGE = 4;
/** Below this, a menu scrolls as one piece: its list alone would be a sliver. */
const TIGHT = 300;

/** The part of the window `el` can be seen in: inside every ancestor that clips. */
function visibleBounds(el: HTMLElement) {
  const view = window.visualViewport;
  const bounds = {
    left: 0,
    top: view?.offsetTop ?? 0,
    right: document.documentElement.clientWidth,
    bottom: view ? view.offsetTop + view.height : window.innerHeight,
  };
  for (let node = el.parentElement; node && node !== document.body; node = node.parentElement) {
    const { overflowX, overflowY } = getComputedStyle(node);
    if (overflowX === "visible" && overflowY === "visible") continue;
    const box = node.getBoundingClientRect();
    bounds.left = Math.max(bounds.left, box.left);
    bounds.top = Math.max(bounds.top, box.top);
    bounds.right = Math.min(bounds.right, box.right);
    bounds.bottom = Math.min(bounds.bottom, box.bottom);
  }
  return bounds;
}

/**
 * Keep an absolutely placed menu on screen. It opens above its anchor (its
 * positioned ancestor), below when only that side has room for it, and is
 * never taller than the side it is on. The stylesheet reads the answer:
 * `data-side`, `data-tight`, `--menu-room` and `--menu-shift`.
 */
function fitMenu(panel: HTMLElement) {
  const anchor = panel.offsetParent;
  if (!(anchor instanceof HTMLElement)) return;
  const bounds = visibleBounds(anchor);
  const at = anchor.getBoundingClientRect();
  panel.style.setProperty("--menu-room", "100vh");
  panel.removeAttribute("data-tight");
  const wanted = panel.offsetHeight;
  const above = at.top - bounds.top - GAP - EDGE;
  const below = bounds.bottom - at.bottom - GAP - EDGE;
  const side = above >= wanted || above >= below ? "above" : "below";
  const room = Math.max(0, side === "above" ? above : below);
  panel.dataset.side = side;
  panel.toggleAttribute("data-tight", room < Math.min(wanted, TIGHT));
  panel.style.setProperty("--menu-room", `${room}px`);
  const over = at.left + panel.offsetWidth - (bounds.right - EDGE);
  const shift = Math.min(Math.max(0, over), Math.max(0, at.left - bounds.left - EDGE));
  panel.style.setProperty("--menu-shift", `${-shift}px`);
}

/** Fit the `[data-popover-panel]` of each `<details>` for as long as it is open. */
export function useFitMenus(root: RefObject<HTMLElement | null>, mounted: boolean) {
  useEffect(() => {
    const row = root.current;
    if (!row || typeof ResizeObserver === "undefined") return;
    const fit = () => {
      for (const panel of row.querySelectorAll<HTMLElement>("details[open] > [data-popover-panel]")) fitMenu(panel);
    };
    // The `open` attribute, not the toggle event: that one fires a frame late,
    // and the menu would be seen jumping into place.
    const opened = new MutationObserver(fit);
    opened.observe(row, { subtree: true, attributes: true, attributeFilter: ["open"] });
    // Typing grows the prompt and a sign-in answer grows the page: both move the row.
    const moved = new ResizeObserver(fit);
    for (let node: HTMLElement | null = row; node && node !== document.body; node = node.parentElement) moved.observe(node);
    // A menu scrolls inside itself without moving; only its page's scroll matters.
    const scrolled = (event: Event) => {
      if (event.target instanceof Node && event.target.contains(row)) fit();
    };
    document.addEventListener("scroll", scrolled, true);
    window.visualViewport?.addEventListener("resize", fit);
    return () => {
      opened.disconnect();
      moved.disconnect();
      document.removeEventListener("scroll", scrolled, true);
      window.visualViewport?.removeEventListener("resize", fit);
    };
  }, [root, mounted]);
}
