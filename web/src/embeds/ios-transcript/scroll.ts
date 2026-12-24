// One owner for where the transcript sits, and it is this file.
//
// Native owns the INTENT ("the reader deliberately dragged away from the
// bottom") because only it observes the drag. This side owns the GEOMETRY and
// every correction to it, because only the page can see a row change height
// in the frame it happens:
//
//   pinned    the last row's bottom edge stays at the bottom of the viewport.
//   reading   the row at the top of the viewport stays where it is on screen,
//             whatever changes above it (history arriving, an image loading,
//             a tool opening its output, a keyboard resizing the viewport).
//
// WebKit's own scroll anchoring (on since iOS 27) is off here (`overflow-anchor`
// in transcript.css): it loses its place when the row it holds is rebuilt, and
// beside these corrections it applies every one of them twice. Both corrections
// run in the same frame as the change that needs them (resize and
// ResizeObserver callbacks run after layout and before paint), never a frame
// later, so a correction is never visible as a jump. Native renders nothing
// while the reader's finger or momentum is moving the page, because `scrollY`
// is stale here then.
//
// Why opt out rather than rely on WebKit (iOS 27.0 simulator, row movement in
// points): with both on, 30 older rows moved the reader 8,201 and a growing row
// above 1,639. WebKit alone is right for those (0.2-0.4) but loses its place at
// scroll offset 0 (8,622) and when its anchor row is rebuilt (8,812). The page
// alone is right for all of them except mid-scroll (36), which native fixes by
// not rendering while the page moves. Playwright's WebKit did not show the
// double correction, which is why the simulator-WebKit tests exist.
let stickToBottom = true;

interface Anchor {
  node: Element;
  /**
   * Where `node` sits in the document (top edge plus scroll offset). A reader
   * scrolling does not change this; only layout above the node does, which is
   * exactly the movement to cancel. Comparing viewport positions instead
   * would undo a scroll that has not yet fired its event.
   */
  docY: number;
  /**
   * When `node` is a row inside a top-level row (a call in an open work row),
   * that top-level row and the row's `data-open-key`, so the row is found
   * again when its top-level row is rebuilt.
   */
  within?: { outer: Element; key: string };
  /** Rows around it, nearest first, so a vanished anchor has a successor. */
  fallbacks: { node: Element; docY: number }[];
}

/** Rows remembered on each side of the anchor. */
const FALLBACK_ROWS = 12;

let anchor: Anchor | null = null;
/**
 * Points the page has scrolled itself to cancel layout shifts above the reader
 * (never counting a pin or the reader's own scroll). A debug probe reads it:
 * movement of the anchor row in the document minus this is drift the reader saw.
 */
let corrected = 0;
/**
 * Layout shifts the page absorbed, by cause. "render" is a payload changing
 * rows above the reader (history arriving): the old renderer compensated for
 * that case too. "layout" is anything else moving rows above them (an image
 * arriving, a disclosure opening, the viewport resizing): nothing compensated
 * for those before, so this is the movement a reader would have seen.
 */
type ShiftSource = "render" | "layout";
const shiftStats = {
  render: { count: 0, total: 0, max: 0 },
  layout: { count: 0, total: 0, max: 0 },
};

export function scrollStats() {
  const round = (b: { count: number; total: number; max: number }) => ({ count: b.count, total: Math.round(b.total), max: Math.round(b.max) });
  return { corrected, render: round(shiftStats.render), layout: round(shiftStats.layout) };
}
/** Root height at the last ResizeObserver callback; a mismatch means a layout shift is pending. */
let observedHeight = -1;

export function isStickingToBottom(): boolean {
  return stickToBottom;
}

/** `window.setStickToBottom`: native publishes the reader's scroll intent. */
export function setStickToBottom(stick: unknown): void {
  stickToBottom = !!stick;
  if (!stickToBottom) captureAnchor();
}

function root(): Element | null {
  return document.getElementById("root");
}

export function maxScroll(): number {
  return Math.max(0, document.documentElement.scrollHeight - window.innerHeight);
}

export function distanceFromBottom(): number {
  return Math.max(0, maxScroll() - window.scrollY);
}

export function pinToBottom(): void {
  // WebKit can retain an out-of-range DOM scrollY even after UIKit clamps its
  // native offset. Supply the real maximum, not the document height.
  if (window.innerHeight <= 0) return;
  const target = maxScroll();
  // Always write: native's offset can be stale while the DOM already reads the
  // target, and the write is what re-syncs UIScrollView.
  window.scrollTo(0, target);
}

/** Remember which row is at the top of the viewport and where. */
export function captureAnchor(): void {
  const el = root();
  if (!el) return;
  let found: Anchor | null = null;
  const rows: { node: Element; docY: number }[] = [];
  const scrollY = window.scrollY;
  const at = (node: Element) => ({ node, docY: node.getBoundingClientRect().top + scrollY });
  const first = Array.from(el.children).find((child) => child.getBoundingClientRect().bottom > 0.5);
  if (first) {
    rows.push(at(first));
    let below = first.nextElementSibling;
    let above = first.previousElementSibling;
    for (let i = 0; i < FALLBACK_ROWS && (below || above); i++) {
      if (below) {
        rows.push(at(below));
        below = below.nextElementSibling;
      }
      if (above) {
        rows.push(at(above));
        above = above.previousElementSibling;
      }
    }
  }
  if (rows.length) found = { node: rows[0].node, docY: rows[0].docY, fallbacks: rows.slice(1) };
  // A tall top-level row (an open work row of calls) holds the rows the
  // reader is actually reading. One of those changing height above the top
  // edge moves them without moving the top-level row, so anchor the
  // innermost keyed row there and keep the top-level row as its successor.
  const inner = first ? innermostKeyedRow(first) : null;
  if (found && first && inner) {
    found = {
      node: inner,
      docY: inner.getBoundingClientRect().top + scrollY,
      within: { outer: first, key: inner.getAttribute("data-open-key")! },
      fallbacks: rows,
    };
  }
  anchor = found;
  observedHeight = el.getBoundingClientRect().height;
}

/**
 * The deepest row with a `data-open-key` inside `outer` that crosses the top
 * of the viewport, or failing that the first one just below it. Walks one
 * child per level, so a work row of hundreds of calls costs a few reads.
 */
function innermostKeyedRow(outer: Element): Element | null {
  let found: Element | null = null;
  let node: Element = outer;
  for (;;) {
    let next: Element | null = null;
    for (const child of Array.from(node.children)) {
      const rect = child.getBoundingClientRect();
      if (rect.height <= 0) continue;
      if (rect.bottom > 0.5) {
        next = child;
        break;
      }
    }
    if (!next) return found;
    if (next.hasAttribute("data-open-key")) found = next;
    // A row that starts below the edge is the one to hold; nothing inside it is nearer.
    if (next.getBoundingClientRect().top > 0.5) return found;
    node = next;
  }
}

/** A rebuilt row keeps its place: the anchor follows it to its new node. */
export function retargetAnchor(replaced: Map<Element, Element>): void {
  if (!anchor || replaced.size === 0) return;
  const to = (node: Element) => replaced.get(node) ?? node;
  let node = to(anchor.node);
  let within = anchor.within;
  if (within && replaced.has(within.outer)) {
    // The top-level row was rebuilt: find the same inner row in the new one.
    const outer = to(within.outer);
    const key = within.key;
    const again = Array.from(outer.querySelectorAll("[data-open-key]")).find((e) => e.getAttribute("data-open-key") === key);
    node = again ?? node;
    within = again ? { outer, key } : undefined;
  }
  anchor = {
    node,
    docY: anchor.docY,
    within,
    fallbacks: anchor.fallbacks.map((f) => ({ node: to(f.node), docY: f.docY })),
  };
}

/**
 * WebKit scrolls to whole points, so a correction can fall short by a fraction. The
 * next one pays it: re-anchoring on the rounded place lost up to a point per update,
 * always the same way, and history arriving in pieces walked the reader's row off.
 * It holds only while the page is still where that correction left it.
 */
let owed = { points: 0, at: -1 };

function restoreAnchor(source: ShiftSource): void {
  if (!anchor) return;
  const candidates = [{ node: anchor.node, docY: anchor.docY }, ...anchor.fallbacks];
  // A row inside a closed disclosure has no box to measure.
  const live = candidates.find((c) => c.node.isConnected && c.node.getClientRects().length > 0);
  if (!live) return;
  const delta = live.node.getBoundingClientRect().top + window.scrollY - live.docY;
  if (Math.abs(delta) > 0.5) {
    const before = window.scrollY;
    const target = before + delta + (owed.at === before ? owed.points : 0);
    window.scrollTo(0, Math.round(target));
    const short = target - window.scrollY;
    // More than a fraction is the end of the document, not rounding.
    owed = { points: Math.abs(short) < 1 ? short : 0, at: window.scrollY };
    corrected += window.scrollY - before;
    const bucket = shiftStats[source];
    bucket.count += 1;
    bucket.total += Math.abs(delta);
    bucket.max = Math.max(bucket.max, Math.abs(delta));
  }
  captureAnchor();
}

/** The row at the top of the viewport and where its top edge is on screen. */
export function readingRow(): { node: Element; top: number } | null {
  captureAnchor();
  if (!anchor) return null;
  // The top-level row: a reloaded document is found again by its item key.
  const node = anchor.within?.outer ?? anchor.node;
  return { node, top: node.getBoundingClientRect().top };
}

/** Put `node` back where `readingRow` saw it, in a document that was reloaded. */
export function showRowAt(node: Element, top: number): void {
  window.scrollTo(0, node.getBoundingClientRect().top + window.scrollY - top);
  captureAnchor();
}

/** Bring the page to where the reader expects it after anything changed. */
export function settle(source: ShiftSource = "layout"): void {
  if (stickToBottom) pinToBottom();
  else restoreAnchor(source);
}

/** Test seam: a fresh document state, as after a document load. */
export function resetScrollForTesting(): void {
  stickToBottom = true;
  anchor = null;
  observedHeight = -1;
  owed = { points: 0, at: -1 };
  corrected = 0;
  for (const bucket of Object.values(shiftStats)) {
    bucket.count = 0;
    bucket.total = 0;
    bucket.max = 0;
  }
}

export function installScrollOwner(rootElement: Element): void {
  window.addEventListener("resize", () => settle("layout"));
  if (window.visualViewport) window.visualViewport.addEventListener("resize", () => settle("layout"));
  // Track where the reader holds still, unless a layout shift is waiting for
  // its ResizeObserver callback: reading geometry now would bake the shift in.
  window.addEventListener(
    "scroll",
    () => {
      if (stickToBottom) return;
      if (rootElement.getBoundingClientRect().height !== observedHeight) return;
      captureAnchor();
    },
    { passive: true },
  );
  // WebKit always has ResizeObserver; the guard only spares jsdom.
  if (typeof ResizeObserver !== "undefined") {
    new ResizeObserver(() => {
      settle("layout");
      observedHeight = rootElement.getBoundingClientRect().height;
    }).observe(rootElement);
  }
}
