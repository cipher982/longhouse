// WebKit backs every block that scrolls sideways (code, a wide table, a diff)
// with a native UIScrollView and about eight helper views, on screen or not,
// and the app's main thread pays for all of them on every frame of a scroll.
// Measured in the iOS 27 simulator with one such block per row: 0.55 ms a frame
// at 40 rows, 3.1 at 300 and 5.7 at 1,000, of the 8.3 ms a 120 Hz frame has.
// So only blocks near the viewport may scroll; the rest are clipped, which
// keeps their size and their sideways offset and needs no native view.

const SIDE_SCROLLERS = "pre, .table-wrap, .diff, .failure-preview";
/** Clips a block (transcript.css). A block nothing observes never gets it. */
const PARKED = "parked-scroller";
/** Far enough ahead that a flick does not outrun the observer. */
const NEAR = "800px 0px";

let observer: IntersectionObserver | null = null;

function moved(entries: IntersectionObserverEntry[]): void {
  for (const { target, isIntersecting } of entries) {
    // A rebuilt row leaves its old blocks behind.
    if (!target.isConnected) observer?.unobserve(target);
    else target.classList.toggle(PARKED, !isIntersecting);
  }
}

/** Park every block in newly built rows until it comes near the viewport. */
export function parkSideScrollers(scope: ParentNode): void {
  // WebKit always has IntersectionObserver; the guard only spares jsdom.
  if (typeof IntersectionObserver === "undefined") return;
  observer ??= new IntersectionObserver(moved, { rootMargin: NEAR });
  for (const block of scope.querySelectorAll(SIDE_SCROLLERS)) {
    block.classList.add(PARKED);
    observer.observe(block);
  }
}
