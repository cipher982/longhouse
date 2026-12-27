import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { TimelineItem } from "@/shared/session/model";
import {
  isLivePreviewTimelineItem,
  isReadingPromptEvent,
  messagePhase,
  newestTime,
  recallReading,
  rememberReading,
  resolveReturnPlacement,
  RETURN_WINDOW_MS,
  timelineItemIdentity,
  timelineItemTime,
  type ReadingMemory,
  type ReadingRow,
} from "@/shared/session/model";
import { useScrollToLoad } from "../useScrollToLoad";
import type { OutboxEntry } from "../OutboxRow";
import { type EventFilter, timelineItemRowId, timelineRowTop } from "./timelineHelpers";

interface UseTimelineScrollOptions {
  /** Keys the reader's place across visits (the session id); null keeps none. */
  readingKey?: string | null;
  /** Whether the session is unread (for cold-open placement when no local memory exists). */
  sessionUnread?: boolean;
  /** Whether the session is actively running/streaming (cold opens follow the live tail). */
  sessionRunning?: boolean;
  /** Whether the session facts have loaded (so `sessionUnread` can latch on first sight). */
  sessionFactsLoaded?: boolean;
  items: TimelineItem[];
  /** Item identity → rendered row id; folded work rows map every item they hold. */
  rowIdByItem?: ReadonlyMap<string, string>;
  loadedEntries: number;
  hasPreviousPage: boolean;
  isFetchingPreviousPage: boolean;
  onFetchPreviousPage: () => void;
  hasDock: boolean;
  listRef?: (node: HTMLDivElement | null) => void;
  outbox: OutboxEntry[];
  eventFilter: EventFilter;
  searchQuery: string;
  foldsWork: boolean;
}

const STICK_THRESHOLD = 24;
/** Rows remembered after the reader's row, so a row that vanishes has a successor. */
const ANCHOR_FALLBACK_ROWS = 4;

/**
 * Screen position with the reader's own scrolling factored out. A banner
 * above the list can move the whole viewport just as a decoded image can
 * move a row. Include both, without undoing a pending wheel event.
 */
interface ReadingAnchor {
  node: HTMLElement;
  id: string;
  offset: number;
}

/** Where the reader's eye rests: a third of the way down the viewport. */
const EYE_LINE = 1 / 3;
const ROW_SELECTOR = "[data-row-kind][id], [data-testid='session-timeline-row'][id]";

const layoutOffset = (container: HTMLElement, node: HTMLElement) =>
  node.getBoundingClientRect().top + container.scrollTop;

/**
 * The rows under the reader's eye, nearest first: the innermost row crossing
 * the eye line (a work row opened around it holds many), then the top-level
 * rows from there down. Anchoring at the eye, not the top edge, keeps what is
 * being read still when the row crossing the top edge changes height: its top
 * stays put while everything below it moves.
 */
function readingAnchors(container: HTMLElement, rows: HTMLElement): ReadingAnchor[] {
  const eye = container.getBoundingClientRect().top + container.clientHeight * EYE_LINE;
  const children = rows.children;
  let lo = 0;
  let hi = children.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (children[mid].getBoundingClientRect().bottom > eye) hi = mid;
    else lo = mid + 1;
  }
  const out: ReadingAnchor[] = [];
  const take = (node: HTMLElement) => {
    if (node.getBoundingClientRect().height <= 0) return;
    out.push({ node, id: node.id, offset: layoutOffset(container, node) });
  };
  const at = children[lo] as HTMLElement | undefined;
  if (at) {
    let inner: HTMLElement | undefined;
    for (const node of at.querySelectorAll<HTMLElement>(ROW_SELECTOR)) {
      const box = node.getBoundingClientRect();
      if (box.height > 0 && box.top <= eye && box.bottom > eye) inner = node;
    }
    if (inner) take(inner);
  }
  for (let index = lo; index < children.length && out.length <= ANCHOR_FALLBACK_ROWS; index += 1) {
    take(children[index] as HTMLElement);
  }
  return out;
}

/**
 * Puts the remembered row back where it was in the content by scrolling the
 * difference. A row is found by its id, and a node React reused for another
 * row (its id changed: a work row's id follows its first item, which changes
 * when older calls fold into it) does not count. False when no remembered row
 * is still drawn.
 */
function holdReadingAnchor(container: HTMLElement, rows: HTMLElement, anchors: ReadingAnchor[]): boolean {
  for (const anchor of anchors) {
    const node = anchor.id
      ? (document.getElementById(anchor.id) as HTMLElement | null)
      : anchor.node.isConnected
        ? anchor.node
        : null;
    if (!node || !rows.contains(node) || node.getBoundingClientRect().height <= 0) continue;
    const shift = layoutOffset(container, node) - anchor.offset;
    if (Math.abs(shift) >= 0.5) container.scrollTop += shift;
    return true;
  }
  return false;
}

interface ReturnState {
  memory: ReadingMemory | null;
  initialUnread: boolean;
  isRunning: boolean;
  until: number;
}

function buildReadingRows(
  items: readonly TimelineItem[],
  rowIdByItem?: ReadonlyMap<string, string>,
): ReadingRow[] {
  return items.map((item) => {
    const key = rowIdByItem?.get(timelineItemIdentity(item)) ?? timelineItemRowId(item) ?? "";
    const isMessage = item.kind === "message";
    const isReply =
      isMessage &&
      item.event.role === "assistant" &&
      !item.event.api_error &&
      (Boolean(item.event.content_text?.trim()) || (item.event.media_refs?.length ?? 0) > 0);
    return {
      key,
      isPrompt: isMessage && isReadingPromptEvent(item.event),
      isReply,
      phase: isMessage ? messagePhase(item.event) : null,
      timestampMs: isLivePreviewTimelineItem(item) ? null : timelineItemTime(item),
    };
  });
}

function newestSavedItemTime(items: readonly TimelineItem[]): number | null {
  const times: (number | null)[] = [];
  for (let i = Math.max(0, items.length - 32); i < items.length; i += 1) {
    const item = items[i];
    times.push(isLivePreviewTimelineItem(item) ? null : timelineItemTime(item));
  }
  return newestTime(times);
}

export function useTimelineScroll({
  readingKey = null,
  sessionUnread = false,
  sessionRunning = false,
  sessionFactsLoaded = false,
  items,
  rowIdByItem,
  loadedEntries,
  hasPreviousPage,
  isFetchingPreviousPage,
  onFetchPreviousPage,
  hasDock,
  listRef,
  outbox,
  eventFilter,
  searchQuery,
  foldsWork,
}: UseTimelineScrollOptions) {
  const scrollContainerRef = useRef<HTMLDivElement | null>(null);
  const [rowsElement, setRowsElement] = useState<HTMLDivElement | null>(null);
  const rowsRef = useRef<HTMLDivElement | null>(null);
  rowsRef.current = rowsElement;
  // The reader's place while they are away from the bottom. Browser scroll
  // anchoring is off on the list (session-workspace.css): it would correct
  // the same shift this does, a second time.
  const anchorsRef = useRef<ReadingAnchor[]>([]);
  const itemsRef = useRef(items);
  itemsRef.current = items;
  const rowIdByItemRef = useRef(rowIdByItem);
  rowIdByItemRef.current = rowIdByItem;
  // Coming back to a session (shared/session/model/readingMemory.ts). The
  // rows that arrived often come a moment after the cached transcript draws,
  // so the return stays armed for RETURN_WINDOW_MS until they do, and any
  // input from the reader (wheel, touch, key, pointer) or a send disarms it.
  const initializedKeyRef = useRef<string | null | undefined>(undefined);
  const returnRef = useRef<ReturnState | null>(null);
  const seenThroughRef = useRef<number | null>(null);
  const latchedUnreadRef = useRef(false);
  const hadSavedAtMountRef = useRef(false);
  const userInteractedRef = useRef(false);

  if (initializedKeyRef.current !== readingKey) {
    initializedKeyRef.current = readingKey;
    const saved = readingKey ? recallReading(readingKey) : undefined;
    const coldUnread = !saved && Boolean(readingKey) && sessionUnread && !sessionRunning;
    hadSavedAtMountRef.current = Boolean(saved);
    latchedUnreadRef.current = sessionFactsLoaded || Boolean(saved);
    userInteractedRef.current = false;
    returnRef.current =
      saved || coldUnread
        ? {
            memory: saved ?? null,
            initialUnread: coldUnread,
            isRunning: sessionRunning,
            until: Date.now() + RETURN_WINDOW_MS,
          }
        : null;
    seenThroughRef.current = saved?.seenThrough ?? null;
  } else if (
    readingKey &&
    !latchedUnreadRef.current &&
    sessionFactsLoaded &&
    !userInteractedRef.current &&
    !hadSavedAtMountRef.current
  ) {
    latchedUnreadRef.current = true;
    if (sessionUnread && !sessionRunning) {
      returnRef.current = {
        memory: null,
        initialUnread: true,
        isRunning: false,
        until: Date.now() + RETURN_WINDOW_MS,
      };
    }
  }
  const paneRef = useRef<HTMLDivElement | null>(null);
  const dockRef = useRef<HTMLDivElement | null>(null);
  const stripHoldRef = useRef(0);

  const attachScrollContainer = useCallback(
    (node: HTMLDivElement | null) => {
      scrollContainerRef.current = node;
      listRef?.(node);
    },
    [listRef],
  );

  const { stalled: olderStalled, retry: retryOlder } = useScrollToLoad({
    rootRef: scrollContainerRef,
    enabled: hasPreviousPage,
    loading: isFetchingPreviousPage,
    onLoad: onFetchPreviousPage,
    // The loaded entry count, not the first row: an older page of tool calls
    // folds into the top row and leaves its identity unchanged, so a page that
    // landed looked like one that brought nothing and loading stalled.
    contentKey: loadedEntries,
  });

  const prevScrollHeightRef = useRef(0);
  const prevItemCountRef = useRef(0);
  const prevFirstItemKeyRef = useRef<string | null>(null);
  const prevLastItemKeyRef = useRef<string | null>(null);
  const prevFirstRowIdRef = useRef<string | null>(null);
  const prevFirstRowTopRef = useRef<number | null>(null);
  // Remember whether the user was "at the bottom" *before* items or layout mutated.
  // If they were, new entries and dock/content resizes stay glued to the bottom;
  // if not, viewport stays put so the user doesn't get yanked mid-read.
  // Threshold is tight (24px) so scrolling up even a couple lines disengages
  // auto-follow immediately instead of yanking the user back down.
  const wasAtBottomRef = useRef(true);
  const lastScrollTopRef = useRef(0);
  const lastScrollHeightRef = useRef(0);
  const lastClientHeightRef = useRef(0);
  const scrollingToBottomRef = useRef(false);

  // Unread counter — increments while user is scrolled up and new items append.
  // Resets to 0 when the user is back at the bottom.
  const [unreadCount, setUnreadCount] = useState(0);
  const [isScrolledAway, setIsScrolledAway] = useState(false);

  const recordScrollGeometry = useCallback((container: HTMLDivElement) => {
    lastScrollTopRef.current = container.scrollTop;
    lastScrollHeightRef.current = container.scrollHeight;
    lastClientHeightRef.current = container.clientHeight;
  }, []);

  /**
   * Remembers the reader's place, a layout read of the rows at the top of the
   * viewport. Only a reader away from the bottom has one: a pinned page skips
   * the read, and the scroll that takes the reader away captures it.
   */
  const captureReadingAnchor = useCallback((container: HTMLDivElement) => {
    const rows = rowsRef.current;
    anchorsRef.current = rows && !wasAtBottomRef.current ? readingAnchors(container, rows) : [];
  }, []);

  /**
   * Away from the bottom, the row the reader was reading stays where it was.
   * The caller captures the place again once it is done moving the list.
   */
  const holdReaderPlace = useCallback((container: HTMLDivElement): boolean => {
    const rows = rowsRef.current;
    return !wasAtBottomRef.current && rows !== null && holdReadingAnchor(container, rows, anchorsRef.current);
  }, []);

  // React can insert a banner without changing any rows. Restore the
  // reading position in that commit, before the next animation frame.
  // ResizeObserver still handles changes outside React (e.g. image load).
  useLayoutEffect(() => {
    const container = scrollContainerRef.current;
    if (!container || wasAtBottomRef.current || container.clientHeight === lastClientHeightRef.current) return;
    if (holdReaderPlace(container)) {
      recordScrollGeometry(container);
      captureReadingAnchor(container);
    }
  });

  /** Writes where the reader is now, for the next visit. */
  const rememberPlace = useCallback(
    (container: HTMLDivElement) => {
      if (!readingKey || returnRef.current) return;
      if (wasAtBottomRef.current) {
        seenThroughRef.current = newestSavedItemTime(itemsRef.current) ?? seenThroughRef.current;
      }
      const anchor = wasAtBottomRef.current ? undefined : anchorsRef.current[0];
      // Away from the tail with no row measured yet (the rows element is not
      // in state on the first commit): keep the place already remembered.
      if (!wasAtBottomRef.current && !anchor) return;
      rememberReading(readingKey, {
        atBottom: wasAtBottomRef.current,
        seenThrough: seenThroughRef.current,
        rowId: anchor?.id || null,
        rowOffset: anchor ? anchor.offset - container.scrollTop - container.getBoundingClientRect().top : 0,
      });
    },
    [readingKey],
  );

  /**
   * Places a returning or cold-opening unread reader using the shared landing
   * rule. True when it moved the list; false leaves the caller's placement,
   * and the return stays armed only while it waits for catch-up rows to draw.
   */
  const placeReturningReader = useCallback((container: HTMLDivElement): boolean => {
    const state = returnRef.current;
    // The rows element reaches state a commit after the first rows draw;
    // the scroller holds them either way.
    const rowsEl = rowsRef.current ?? container;
    if (!state) return false;
    const viewTop = container.getBoundingClientRect().top;
    const measureTop = (id: string): number | null => {
      if (!id) return null;
      const node = document.getElementById(id);
      if (!node || !rowsEl.contains(node)) return null;
      const box = node.getBoundingClientRect();
      return box.height > 0 ? box.top - viewTop : null;
    };
    const placement = resolveReturnPlacement({
      memory: state.memory,
      expired: Date.now() > state.until,
      initialUnread: state.initialUnread,
      isRunning: state.isRunning,
      rows: buildReadingRows(itemsRef.current, rowIdByItemRef.current),
      measureTop,
      viewportHeight: container.clientHeight,
    });
    if (placement.kind === "wait") return false;
    returnRef.current = null;
    if (placement.kind === "none") return false;
    const targetTop = measureTop(placement.target.key);
    if (targetTop === null) return false;
    container.scrollTop += targetTop - placement.target.gap;
    wasAtBottomRef.current = container.scrollHeight - container.scrollTop - container.clientHeight < STICK_THRESHOLD;
    scrollingToBottomRef.current = false;
    setIsScrolledAway(!wasAtBottomRef.current && container.scrollHeight - container.scrollTop - container.clientHeight > 240);
    return true;
  }, []);

  const pinToBottom = useCallback(
    (container: HTMLDivElement) => {
      scrollingToBottomRef.current = false;
      container.scrollTop = container.scrollHeight;
      wasAtBottomRef.current = true;
      recordScrollGeometry(container);
    },
    [recordScrollGeometry],
  );

  // The status strip floats above the dock so live lines appearing or clearing
  // mid-turn never resize the dock or push transcript rows down. Publish its
  // measured height so the Jump to live pill and readout rail clear it, and
  // keep a monotonic bottom-padding high-water mark so multi-line states
  // (goal/plan + now + background) lift pinned rows cleanly above the strip
  // without shrinking back down when a line clears.
  useLayoutEffect(() => {
    const pane = paneRef.current;
    const dockEl = dockRef.current;
    if (!pane || !dockEl) return;
    let stripEl: HTMLElement | null = null;
    const bindStrip = (observer: ResizeObserver | null) => {
      const next = dockEl.querySelector<HTMLElement>('[data-testid="session-status-strip"]');
      if (next === stripEl) return;
      if (stripEl && observer) observer.unobserve(stripEl);
      stripEl = next;
      if (stripEl && observer) observer.observe(stripEl);
    };
    const publish = () => {
      const stripHeight = stripEl ? stripEl.offsetHeight : 0;
      pane.style.setProperty("--session-status-strip-height", `${stripHeight}px`);
      pane.style.setProperty("--session-dock-height", `${dockEl.offsetHeight + stripHeight}px`);
      if (stripHeight > stripHoldRef.current) {
        const prevHold = stripHoldRef.current;
        stripHoldRef.current = stripHeight;
        pane.style.setProperty("--session-status-strip-hold", `${stripHeight}px`);
        if (stripHeight > 64 && prevHold < stripHeight && wasAtBottomRef.current) {
          const container = scrollContainerRef.current;
          if (container) pinToBottom(container);
        }
      }
    };
    if (typeof ResizeObserver === "undefined") {
      bindStrip(null);
      publish();
      return;
    }
    const resizeObserver = new ResizeObserver(publish);
    resizeObserver.observe(dockEl);
    bindStrip(resizeObserver);
    publish();
    const mutationObserver =
      typeof MutationObserver !== "undefined"
        ? new MutationObserver(() => {
            bindStrip(resizeObserver);
            publish();
          })
        : null;
    mutationObserver?.observe(dockEl, { childList: true, subtree: true });
    return () => {
      mutationObserver?.disconnect();
      resizeObserver.disconnect();
    };
  }, [hasDock, pinToBottom]);

  const jumpToBottomSmooth = useCallback(
    (container: HTMLDivElement) => {
      const reducedMotion =
        typeof window !== "undefined" &&
        typeof window.matchMedia === "function" &&
        window.matchMedia("(prefers-reduced-motion: reduce)").matches;
      const distance = container.scrollHeight - container.scrollTop - container.clientHeight;
      wasAtBottomRef.current = true;
      setUnreadCount(0);
      setIsScrolledAway(false);
      if (distance <= 0 || reducedMotion || typeof container.scrollTo !== "function") {
        pinToBottom(container);
        return;
      }
      scrollingToBottomRef.current = true;
      recordScrollGeometry(container);
      container.scrollTo({
        top: container.scrollHeight,
        behavior: "smooth",
      });
    },
    [pinToBottom, recordScrollGeometry],
  );

  // The work window leaves when a reply follows its work or a failure takes
  // its place, and both are usually shorter. A reader pinned to the bottom
  // would see the scroller clamp to the shorter transcript and every line on
  // screen drop by the difference, so the space it took stays above the live
  // line (under the rows, where no line closes them) until rows after its work
  // fill it: the line itself holds still. Only rows below what is already drawn
  // fill it: a saved row can reach the page after a reply that started
  // streaming and goes in above it, and taking that row out of the held space
  // would push the reply down. History loading above never uses it
  // up. This runs before the prepend compensation below reads any layout, so
  // that reads the held height and nothing is clamped first.
  const windowHoldRef = useRef<{ shown: boolean; height: number; space: number; work: HTMLElement | null; heldAfter: HTMLElement | null; pad: number; below: number; tail: HTMLElement | null; tailAt: number }>({
    shown: false,
    height: 0,
    space: 0,
    work: null,
    heldAfter: null,
    pad: 0,
    below: 0,
    tail: null,
    tailAt: 0,
  });
  const flatRowsRef = useRef(false);
  flatRowsRef.current = !foldsWork;

  useLayoutEffect(() => {
    const rows = rowsElement;
    if (!rows) return;
    const memo = windowHoldRef.current;
    const box = rows.querySelector<HTMLElement>('[data-testid="session-work-window"]');
    // A filter or search reads rows flat: nothing to hold for.
    const flat = flatRowsRef.current;
    const line = rows.querySelector<HTMLElement>(':scope > [data-testid="session-live-line"]');
    const heldNow = () => parseFloat((line ? line.style.marginTop : rows.style.paddingBottom) || "0");
    const setPad = (px: number) => {
      const value = px > 0 ? `${px}px` : "";
      if (line) line.style.marginTop = value;
      rows.style.paddingBottom = line ? "" : value;
    };
    // Without the held space, which stands above the line.
    const contentBottom = () => {
      const last = rows.lastElementChild as HTMLElement | null;
      return last ? last.offsetTop + last.offsetHeight - (parseFloat(line?.style.marginTop ?? "") || 0) : 0;
    };
    // The row itself, not its id: the id follows its first item, which
    // changes when finished calls regroup.
    // The space is held after the work whose box left, even once later work has
    // a box of its own: that work is what fills it.
    const workBottom = () => {
      const work = memo.heldAfter;
      return work?.isConnected && rows.contains(work) ? work.offsetTop + work.offsetHeight : null;
    };
    // The last row drawn, and how far under the held work it stands.
    const markTail = (bottom: number) => {
      memo.tail = (line ? line.previousElementSibling : rows.lastElementChild) as HTMLElement | null;
      memo.tailAt = memo.tail ? memo.tail.offsetTop - bottom : 0;
    };
    if (memo.shown && !box && !flat && wasAtBottomRef.current && memo.height > 0) {
      setPad(0);
      memo.pad = 0;
      memo.heldAfter = memo.work;
      // Only the box's own space: whatever else shrank in the same commit
      // (a plan, a live preview) is not the box's to hold.
      const pad = Math.min(memo.space, memo.height - rows.offsetHeight);
      const bottom = workBottom();
      if (pad > 0 && bottom !== null) {
        setPad(pad);
        memo.pad = pad;
        memo.below = contentBottom() - bottom;
        markTail(bottom);
        // Reading layout above may have clamped the scroller to the shorter
        // rows; the last recorded position is from before this commit.
        const scroller = scrollContainerRef.current;
        if (scroller && scroller.scrollTop < lastScrollTopRef.current) scroller.scrollTop = lastScrollTopRef.current;
      }
    } else if (memo.pad > 0) {
      const bottom = workBottom();
      // What went in above the last row moved it down: that is not filling.
      if (bottom !== null && memo.tail?.isConnected) memo.below += Math.max(0, memo.tail.offsetTop - bottom - memo.tailAt);
      const pad = flat || bottom === null ? 0 : memo.pad - (contentBottom() - bottom - memo.below);
      setPad(Math.max(0, pad));
      if (pad <= 0) memo.pad = 0;
      if (bottom !== null) markTail(bottom);
    }
    memo.shown = box !== null;
    if (box) {
      // The box grows by a CSS transition: count it at the height it is going to.
      const style = getComputedStyle(box);
      const target = parseFloat(box.style.height) || box.offsetHeight;
      memo.space = target + parseFloat(style.marginTop) + parseFloat(style.marginBottom) + heldNow();
      memo.height = rows.offsetHeight - box.offsetHeight + target;
      memo.work = box.closest<HTMLElement>('[data-row-kind="work"]');
    }
  });

  useLayoutEffect(() => {
    const container = scrollContainerRef.current;
    if (!container) return;

    const newScrollHeight = container.scrollHeight;
    const previousCount = prevItemCountRef.current;
    const previousFirstKey = prevFirstItemKeyRef.current;
    const previousLastKey = prevLastItemKeyRef.current;
    const previousFirstTop = prevFirstRowTopRef.current;
    const currentFirstKey = items.length > 0 ? timelineItemIdentity(items[0]) : null;
    const currentLastKey = items.length > 0 ? timelineItemIdentity(items[items.length - 1]) : null;
    const currentAnchorTop = timelineRowTop(prevFirstRowIdRef.current);
    let prependedCount = 0;
    let appendedCount = 0;
    let tailReplaced = false;

    // Identify which end changed from stable item identity and order. The
    // loaded entry count also rises for live appends, so it cannot identify a
    // pagination prepend by itself. One scan handles a mixed prepend+append
    // (or prepend + live-preview promotion) update without copying the list.
    if (
      previousCount > 0 &&
      items.length > previousCount &&
      previousFirstKey !== null
    ) {
      let previousFirstIndex = -1;
      let previousLastIndex = -1;
      for (let index = 0; index < items.length; index += 1) {
        const key = timelineItemIdentity(items[index]);
        if (key === previousFirstKey && previousFirstIndex < 0) previousFirstIndex = index;
        if (previousLastKey !== null && key === previousLastKey && previousLastIndex < 0) {
          previousLastIndex = index;
        }
      }
      if (previousFirstIndex >= 0) {
        prependedCount = previousFirstIndex;
        if (previousLastIndex >= previousFirstIndex) {
          appendedCount = items.length - previousLastIndex - 1;
        } else if (previousLastKey !== null) {
          tailReplaced = true;
        }
      }
    }

    if (previousCount === 0 && items.length > 0) {
      // Initial load: where the reader left this session, else the tail so
      // the most recent activity is visible out of the box.
      if (!placeReturningReader(container)) pinToBottom(container);
    } else {
      // Away from the bottom, the reader's row holds still whatever changed
      // above it: older pages arriving, a row folding into its card, a group
      // collapsing, a tool block replaced by a shorter one. Without row
      // geometry (a test DOM) the prepend compensation below stands in.
      const held = holdReaderPlace(container);
      if (prependedCount > 0 && !held) {
        const heightDelta = newScrollHeight - prevScrollHeightRef.current;
        // A mixed update also changes tail height. Anchor the first previously
        // visible row when its geometry is available so only the prepended
        // displacement is applied; pagination-only updates retain the
        // existing scrollHeight delta behavior.
        const diff =
          (appendedCount > 0 || tailReplaced) && previousFirstTop !== null && currentAnchorTop !== null
            ? currentAnchorTop - previousFirstTop
            : heightDelta;
        if (diff > 0) container.scrollTop += diff;
      }
      if (
        wasAtBottomRef.current &&
        (appendedCount > 0 || (prependedCount === 0 && newScrollHeight !== prevScrollHeightRef.current))
      ) {
        // A growing reply, tool group, or shrinking preview promotion updates
        // height at the tail without necessarily adding a row.
        pinToBottom(container);
      } else if (appendedCount > 0) {
        setUnreadCount((prev) => prev + appendedCount);
      }
      // The rows that arrived while a returning reader was away, drawn after
      // the cached transcript: place the reader at them instead of the tail.
      if (returnRef.current) placeReturningReader(container);
    }

    recordScrollGeometry(container);
    captureReadingAnchor(container);
    rememberPlace(container);
    prevScrollHeightRef.current = newScrollHeight;
    prevItemCountRef.current = items.length;
    prevFirstItemKeyRef.current = currentFirstKey;
    prevLastItemKeyRef.current = currentLastKey;
    // The first row drawn: the first item may sit inside a closed work row.
    prevFirstRowIdRef.current =
      (rowsElement?.firstElementChild as HTMLElement | null)?.id || (items.length > 0 ? timelineItemRowId(items[0]) : null);
    prevFirstRowTopRef.current = timelineRowTop(prevFirstRowIdRef.current);
  }, [items, loadedEntries, pinToBottom, recordScrollGeometry, rowsElement, holdReaderPlace, captureReadingAnchor, placeReturningReader, rememberPlace]);

  // Keep the viewport glued to the bottom whenever the scroller shrinks (e.g.
  // dock grows when Thinking/composer/attachments appear, or window resizes)
  // or content grows (streaming deltas, image decode, outbox state changes)
  // while pinned. ResizeObserver runs after layout and before paint, so the
  // adjustment lands in the same frame with zero clipping or jump.
  useLayoutEffect(() => {
    const container = scrollContainerRef.current;
    if (!container || typeof ResizeObserver === "undefined") return;
    recordScrollGeometry(container);
    const onResize = () => {
      if (!wasAtBottomRef.current) {
        // A row above the reader changed height on its own (an image
        // decoded, a body loaded, a transition ran).
        holdReaderPlace(container);
        recordScrollGeometry(container);
        captureReadingAnchor(container);
        return;
      }
      if (scrollingToBottomRef.current) {
        // Avoid restarting smooth scroll on every streaming tick; let the
        // active scroll finish (or scrollend settle) and pin once it lands.
        recordScrollGeometry(container);
        return;
      }
      const distance = container.scrollHeight - container.scrollTop - container.clientHeight;
      if (distance > 0) {
        pinToBottom(container);
      } else {
        recordScrollGeometry(container);
      }
    };
    const observer = new ResizeObserver(onResize);
    observer.observe(container);
    if (rowsElement) observer.observe(rowsElement);
    return () => observer.disconnect();
  }, [rowsElement, pinToBottom, recordScrollGeometry, holdReaderPlace, captureReadingAnchor]);

  // Track "at bottom" continuously so the next append or resize knows whether
  // to stick. Separate user upward scrolling from layout-induced gaps (dock
  // growth, content growth) so layout shifts never silently unpin the reader.
  useEffect(() => {
    const container = scrollContainerRef.current;
    if (!container) return;
    recordScrollGeometry(container);
    const onScroll = () => {
      // Scroll events fire before ResizeObserver callbacks in a frame. A row
      // that changed height earlier in this frame has moved the reader's row
      // in the content, which scrolling never does: put it back before this
      // handler records the place, or the move becomes the new place and the
      // observer finds nothing to correct.
      if (!wasAtBottomRef.current && !scrollingToBottomRef.current) holdReaderPlace(container);
      const { scrollTop, scrollHeight, clientHeight } = container;
      const distance = scrollHeight - scrollTop - clientHeight;
      const atBottom = distance < STICK_THRESHOLD;
      const scrolledUp = scrollTop < lastScrollTopRef.current - 1;
      const layoutExpandedGap =
        scrollHeight > lastScrollHeightRef.current ||
        clientHeight < lastClientHeightRef.current;

      if (scrollingToBottomRef.current) {
        if (scrolledUp) {
          scrollingToBottomRef.current = false;
          wasAtBottomRef.current = false;
        } else if (atBottom) {
          scrollingToBottomRef.current = false;
          wasAtBottomRef.current = true;
        } else {
          recordScrollGeometry(container);
          return;
        }
      } else if (wasAtBottomRef.current && !atBottom && !scrolledUp && layoutExpandedGap) {
        pinToBottom(container);
        return;
      } else {
        wasAtBottomRef.current = atBottom;
      }

      recordScrollGeometry(container);
      captureReadingAnchor(container);
      rememberPlace(container);
      setIsScrolledAway(!wasAtBottomRef.current && distance > 240);
      const anchorTop = timelineRowTop(prevFirstRowIdRef.current);
      if (anchorTop !== null) prevFirstRowTopRef.current = anchorTop;
      if (wasAtBottomRef.current) {
        setUnreadCount((prev) => (prev === 0 ? prev : 0));
      }
    };
    const onScrollEnd = () => {
      if (!scrollingToBottomRef.current) return;
      scrollingToBottomRef.current = false;
      if (wasAtBottomRef.current) {
        pinToBottom(container);
      }
    };
    // The reader taking the wheel ends a pending return placement.
    const onInput = () => {
      userInteractedRef.current = true;
      returnRef.current = null;
    };
    const inputs = ["wheel", "touchstart", "keydown", "pointerdown"] as const;
    container.addEventListener("scroll", onScroll, { passive: true });
    container.addEventListener("scrollend", onScrollEnd, { passive: true });
    for (const type of inputs) container.addEventListener(type, onInput, { passive: true });
    return () => {
      container.removeEventListener("scroll", onScroll);
      container.removeEventListener("scrollend", onScrollEnd);
      for (const type of inputs) container.removeEventListener(type, onInput);
    };
  }, [pinToBottom, recordScrollGeometry, captureReadingAnchor, rememberPlace, holdReaderPlace]);

  // A new send always brings the tail into view, wherever the reader was:
  // the user just acted and expects to see their message land. Filtered or
  // searched views hide the outbox, so they are left where they are.
  // Keyed on sends, not visibility: clearing a filter is not a send.
  // Settled receipts placed among the rows are history, not a send.
  const tailOutboxCount = outbox.filter((entry) => entry.placement !== "anchored").length;
  const prevOutboxCountRef = useRef(tailOutboxCount);
  // The typed query, not the debounced one: a send right after typing a
  // search is still a send made while reading filtered history.
  const outboxVisible =
    eventFilter === "all" && !searchQuery.trim() && tailOutboxCount > 0;
  useLayoutEffect(() => {
    const container = scrollContainerRef.current;
    const prevCount = prevOutboxCountRef.current;
    prevOutboxCountRef.current = tailOutboxCount;
    if (!container || !outboxVisible || tailOutboxCount <= prevCount) return;
    userInteractedRef.current = true;
    returnRef.current = null;
    pinToBottom(container);
    setUnreadCount(0);
    setIsScrolledAway(false);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- a send, not a visibility change, scrolls
  }, [tailOutboxCount, pinToBottom]);

  const handleJumpToBottom = useCallback(() => {
    const container = scrollContainerRef.current;
    if (!container) return;
    jumpToBottomSmooth(container);
  }, [jumpToBottomSmooth]);

  return {
    paneRef,
    dockRef,
    olderStalled,
    retryOlder,
    attachScrollContainer,
    setRowsElement,
    unreadCount,
    isScrolledAway,
    handleJumpToBottom,
  };
}
