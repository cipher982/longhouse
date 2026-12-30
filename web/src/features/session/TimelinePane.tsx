import { memo, useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { EmptyState, Spinner } from "@/shared/ui";
import {
  TimelineLivenessProvider,
  type TimelineLiveness,
} from "./RunningCallRow";
import type { SubagentChild, TimelineItem } from "@/shared/session/model";
import {
  backgroundRunningCalls,
  countTimelineItems,
  formatTranscriptSummary,
  isSessionRunningState,
  isToolInteractionRunning,
  liveStep,
  stretchCalls,
  timelineItemContainsSelection,
} from "@/shared/session/model";
import { useDebouncedValue } from "@/shared/hooks/useDebouncedValue";
import type { OutboxEntry } from "./OutboxRow";
import type { TranscriptOrder } from "@/shared/session/model/inputRows";
import { errorDetails } from "@/shared/ui/errorDetails";
import {
  buildSubagentTaskMap,
  computeLastProgressIndex,
  computeNarration,
  filterTimelineItems,
  hasAnyLiteBodies,
  outboxEntryIdentity,
  type EventFilter,
} from "./timeline/timelineHelpers";
import { useTimelineScroll } from "./timeline/useTimelineScroll";
import { useTimelineOutboxPlacement } from "./timeline/useTimelineOutboxPlacement";
import { buildTimelineRows } from "./timeline/buildTimelineRows";
import { getRunningTurnStartMs } from "@/shared/instruments/toolActivity";
import { sessionHasFailedRun } from "@/shared/session/sessionRuntime";
import { requestComposerSend } from "./chat/composerDraft";
import { idsOfThoseBack, type RosterWorker } from "./subagentRoster";
import {
  TimelineFilterBar,
  TimelineHeaderBar,
  TimelineJumpPill,
  TimelineStatusRow,
} from "./timeline/TimelineHeaderAndFilters";

interface TimelinePaneProps {
  items: TimelineItem[];
  /** The session a Continue button sends "continue" to; null when it cannot take a message. */
  continueSessionId?: string | null;
  totalEntries: number;
  loadedEntries: number;
  abandonedEvents: number;
  showAbandonedBranches: boolean;
  onShowAbandonedBranchesChange: (show: boolean) => void;
  hasPreviousPage: boolean;
  isFetchingPreviousPage: boolean;
  onFetchPreviousPage: () => void;
  loading?: boolean;
  error?: unknown;
  controlOnly?: boolean;
  selectedKey: string | null;
  onSelectKey: (key: string) => void;
  /** Called when local filtering hides/reveals the parent-selected key. */
  onVisibleSelectionChange?: (visibleKey: string | null) => void;
  /** Navigation / context content rendered at the start of the header bar. */
  headerLeft?: ReactNode;
  /** Actions rendered at the far right of the header bar. */
  headerRight?: ReactNode;
  /** The app bar's page slot. When set, the header bar renders there (one
   *  top bar for the whole page) instead of above the transcript. */
  headerTarget?: HTMLElement | null;
  /** Readout rail (Phase 4 Instruments), rendered inside the transcript
   *  scroller (so wheel input over it scrolls the transcript) and pinned to
   *  its bottom-right on wide viewports; CSS hides it below 1180px. */
  rail?: ReactNode;
  /** Pinned right-hand turns drawer, rendered beside the pane when pinned. */
  outline?: ReactNode;
  /** Floating right-edge turn ticks and hover card, anchored to the transcript
   *  body viewport when turns are not pinned. */
  turnOverlay?: ReactNode;
  dock?: ReactNode;
  listRef?: (node: HTMLDivElement | null) => void;
  renderMedia?: boolean;
  /** Session provider; its glyph marks assistant turns on the transcript trace. */
  provider?: string | null;
  /** Sends the transcript has not echoed yet: anchored ones stand where the
   *  server put them (`transcriptOrder`), the rest after the last row. */
  outbox?: OutboxEntry[];
  /** Each loaded transcript row's place in the server's order. */
  transcriptOrder?: TranscriptOrder;
  /** Session evidence for running calls (work claim, host). Without it a
   *  running call renders as a plain row and never animates. */
  liveness?: TimelineLiveness | null;
  topBanner?: ReactNode;
  subagents?: readonly SubagentChild[];
  /** Every worker this session is known to have, with its resolved state. */
  workers?: readonly RosterWorker[];
  /** Remembers where the reader left this transcript (the session id), so
   *  coming back opens there. Null for a transcript with no session to key. */
  readingKey?: string | null;
}

const EMPTY_OUTBOX: OutboxEntry[] = [];
const NO_WORKERS: readonly RosterWorker[] = [];
const EMPTY_ORDER: TranscriptOrder = new Map();

export const TimelinePane = memo(function TimelinePane({
  items,
  continueSessionId = null,
  totalEntries,
  loadedEntries,
  abandonedEvents,
  showAbandonedBranches,
  onShowAbandonedBranchesChange,
  hasPreviousPage,
  isFetchingPreviousPage,
  onFetchPreviousPage,
  loading = false,
  error = null,
  controlOnly = false,
  selectedKey,
  onSelectKey,
  onVisibleSelectionChange,
  headerLeft,
  headerRight,
  headerTarget = null,
  rail = null,
  outline = null,
  turnOverlay = null,
  dock = null,
  listRef,
  renderMedia = true,
  provider = null,
  outbox = EMPTY_OUTBOX,
  transcriptOrder = EMPTY_ORDER,
  liveness = null,
  topBanner = null,
  subagents = [],
  workers = NO_WORKERS,
  readingKey = null,
}: TimelinePaneProps) {
  const [eventFilter, setEventFilter] = useState<EventFilter>("all");
  const [searchQuery, setSearchQuery] = useState("");
  const debouncedSearch = useDebouncedValue(searchQuery, 300);

  // A filter or a search reads individual rows.
  const foldsWork = eventFilter === "all" && !debouncedSearch.trim();

  // Expand state: per-tool-row and per-activity-group. Kept local so we don't
  // pollute the URL/selection with transient UI state. Selection ≠ expanded.
  const [expandedTools, setExpandedTools] = useState<Set<string>>(new Set());
  const [expandedGroups, setExpandedGroups] = useState<Set<string>>(new Set());
  const localSelectKeyRef = useRef<string | null>(null);
  const lastRevealedSelectedKeyRef = useRef<string | null>(null);
  const handleSelectKey = useCallback((key: string) => {
    localSelectKeyRef.current = key;
    onSelectKey(key);
  }, [onSelectKey]);
  const toggleTool = useCallback((key: string) => {
    setExpandedTools((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  }, []);
  const toggleGroup = useCallback((key: string) => {
    setExpandedGroups((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  }, []);

  const messageCount = useMemo(
    () => items.filter((item) => item.kind === "message").length,
    [items],
  );
  const toolCallCount = useMemo(
    () => items.reduce((count, item) => {
      if (item.kind === "tool") return count + 1;
      if (item.kind === "activity_group") return count + item.group.interactions.length;
      return count;
    }, 0),
    [items],
  );
  const outsideActiveCount = useMemo(
    () =>
      items.reduce((count, item) => {
        if (item.kind === "message" && item.event.in_active_context === false) return count + 1;
        return count;
      }, 0),
    [items],
  );

  const filteredItems = useMemo(
    () => filterTimelineItems(items, eventFilter, debouncedSearch),
    [items, eventFilter, debouncedSearch],
  );
  // The cut-off notice Continue answers: the session's newest item other than
  // sleep rows, read from every item so a search filter cannot change it.
  const continueEventId = useMemo(() => {
    for (let i = items.length - 1; i >= 0; i--) {
      const item = items[i];
      if (item.kind === "provider_notification" && item.event.machine_sleep) continue;
      return item.kind === "provider_notification" && item.event.api_error?.failure_class === "machine_slept"
        ? item.event.id
        : null;
    }
    return null;
  }, [items]);
  // Narrated steps: a thought leads,
  // and the tool rows that follow it until the next thought or message trail
  // under it as one dim line each. Presentation only: rows keep their own keys
  // and DOM position, so scroll anchoring and open state are untouched. A
  // thought shows the clock only when the minute changed.
  const narration = useMemo(() => computeNarration(filteredItems), [filteredItems]);
  const lastProgressIndex = useMemo(() => computeLastProgressIndex(filteredItems), [filteredItems]);
  const subagentByTaskKey = useMemo(() => buildSubagentTaskMap(subagents, items), [subagents, items]);
  const livenessValue = useMemo(
    () => ({ liveness, provider: provider ?? null, currentRunning: narration.currentRunning }),
    [liveness, provider, narration.currentRunning],
  );
  // A lite page holds long tool calls (input and output) as their previews, so
  // search can't see what was cut; say so beside the match count rather than
  // imply full coverage.
  const searchCoversPreviewsOnly = useMemo(() => hasAnyLiteBodies(items), [items]);

  const visibleSelectedKey = useMemo(() => {
    if (!selectedKey) return null;
    return filteredItems.some((item) => timelineItemContainsSelection(item, selectedKey))
      ? selectedKey
      : null;
  }, [selectedKey, filteredItems]);

  const prevVisibleKeyRef = useRef(visibleSelectedKey);
  useEffect(() => {
    if (prevVisibleKeyRef.current !== visibleSelectedKey) {
      prevVisibleKeyRef.current = visibleSelectedKey;
      onVisibleSelectionChange?.(visibleSelectedKey);
    }
  }, [visibleSelectedKey, onVisibleSelectionChange]);

  const [filtersExpanded, setFiltersExpanded] = useState(false);
  const showFilters = filtersExpanded || eventFilter !== "all" || searchQuery.trim().length > 0;

  // Describe everything loaded, not the filtered view: the count is
  // orientation for the session, and it must not shrink as the reader filters.
  const transcriptSummary = useMemo(
    () =>
      formatTranscriptSummary(countTimelineItems(items), {
        fullyLoaded: loadedEntries >= totalEntries,
      }),
    [items, loadedEntries, totalEntries],
  );

  const {
    visibleOutbox,
    placedOutbox,
    placedIndex,
    tailOutbox,
    livePreviewStart,
    tailPosition,
    messageRowKey,
    foldIdentity,
  } = useTimelineOutboxPlacement({
    items,
    filteredItems,
    outbox,
    transcriptOrder,
    eventFilter,
    debouncedSearch,
  });

  const facts = liveness?.facts ?? null;
  const background = useMemo(() => backgroundRunningCalls(items, facts?.delegation), [items, facts?.delegation]);
  const finishedRef = useRef(new Set<string>());
  useEffect(() => {
    for (const call of stretchCalls(items)) if (!isToolInteractionRunning(call)) finishedRef.current.add(call.key);
  }, [items]);
  // The line that closes an open session's transcript. A filter or a search
  // reads history, and a closed session has no next step.
  const live = useMemo(() => {
    if (!facts || !foldsWork || facts.disposition.state !== "open") return undefined;
    if (sessionHasFailedRun({ session_state: facts })) return null;
    const isDelegated = facts.presentation.primary?.key === "delegated_work";
    // Freshness is the line's own to judge: it says when it can no longer vouch for the step.
    const isWorking = facts.presentation.signal?.state === "working";
    return liveStep(items, {
      working: isWorking && !isDelegated,
      waiting: isWorking && isDelegated && facts.delegation?.blocks_parent === true,
      observedAtMs: Date.parse(facts.activity.observed_at ?? "") || null,
      streamAtMs: Date.parse(liveness?.streamThinkingAt ?? "") || null,
      turnStartMs: getRunningTurnStartMs(facts, items),
      delegation: facts.delegation,
      agentsBack: idsOfThoseBack(workers),
      finished: finishedRef.current,
      thinkingLabel: facts.presentation.primary?.key === "compacting" ? facts.presentation.primary.main_label : null,
    });
  }, [facts, foldsWork, items, liveness?.streamThinkingAt, workers]);

  // Decided once, by what the agent was doing when the send was made: a receipt
  // that changes state later never moves the row across the line.
  const belowLineRef = useRef(new Map<string, boolean>());
  const isBelowLine = (entry: OutboxEntry): boolean => {
    const id = outboxEntryIdentity(entry);
    const known = belowLineRef.current.get(id);
    if (known !== undefined) return known;
    belowLineRef.current.set(id, live != null);
    return live != null;
  };

  const showScopedLoading = loading && filteredItems.length === 0;
  const showScopedError = !loading && !!error && filteredItems.length === 0;
  const emptyTimeline =
    !showScopedLoading &&
    !showScopedError &&
    filteredItems.length === 0 &&
    visibleOutbox.length === 0 &&
    placedOutbox.length === 0;
  const builtTimeline =
    showScopedLoading || showScopedError || emptyTimeline
      ? null
      : buildTimelineRows({
          filteredItems,
          foldsWork,
          livePreviewStart,
          placedOutbox,
          placedIndex,
          tailOutbox,
          tailPosition,
          messageRowKey,
          foldIdentity,
          lastProgressIndex,
          selectedKey,
          onSelectKey: handleSelectKey,
          expandedTools,
          expandedGroups,
          toggleTool,
          toggleGroup,
          renderMedia,
          provider,
          liveness,
          live,
          isBelowLine,
          background,
          subagentByTaskKey,
          workers,
          turnStartMs: facts ? getRunningTurnStartMs(facts, items) : null,
          onContinue: continueSessionId ? () => requestComposerSend(continueSessionId, "continue") : undefined,
          continueEventId,
          narration,
        });

  const selectedWorkKey = builtTimeline?.selectedWorkKey ?? null;
  // A deep link or external selection targeting an item inside a collapsed work
  // stretch or activity group opens its enclosing container once so the reader
  // sees the exact row, without pinning the container open when they later
  // click to collapse it or click rows directly inside it.
  useEffect(() => {
    if (!selectedKey) {
      lastRevealedSelectedKeyRef.current = null;
      return;
    }
    if (localSelectKeyRef.current === selectedKey) {
      lastRevealedSelectedKeyRef.current = selectedKey;
      return;
    }
    if (lastRevealedSelectedKeyRef.current === selectedKey) return;
    const present = items.some((item) => timelineItemContainsSelection(item, selectedKey));
    if (!present) return;

    if (selectedWorkKey) {
      setExpandedGroups((current) => (current.has(selectedWorkKey) ? current : new Set(current).add(selectedWorkKey)));
    }
    if (selectedKey.startsWith("tool:")) {
      const interactionKey = selectedKey.slice("tool:".length);
      const parent = items.find(
        (item) => item.kind === "activity_group" && item.group.interactions.some((interaction) => interaction.key === interactionKey),
      );
      if (!foldsWork && parent && parent.kind === "activity_group") {
        setExpandedGroups((current) => (current.has(parent.group.key) ? current : new Set(current).add(parent.group.key)));
      }
      if (selectedWorkKey || parent) {
        setExpandedTools((current) => (current.has(interactionKey) ? current : new Set(current).add(interactionKey)));
      }
    }
    lastRevealedSelectedKeyRef.current = selectedKey;
  }, [items, selectedKey, selectedWorkKey, foldsWork]);

  const {
    paneRef,
    dockRef,
    olderStalled,
    retryOlder,
    attachScrollContainer,
    setRowsElement,
    unreadCount,
    isScrolledAway,
    handleJumpToBottom,
  } = useTimelineScroll({
    readingKey,
    sessionUnread: liveness?.facts.unread === true,
    sessionRunning: isSessionRunningState(liveness?.facts.activity.state, liveness?.facts.turn?.active_call_count),
    sessionFactsLoaded: liveness != null,
    items,
    rowIdByItem: builtTimeline?.rowIdByItem,
    loadedEntries,
    hasPreviousPage,
    isFetchingPreviousPage,
    onFetchPreviousPage,
    hasDock: Boolean(dock),
    listRef,
    outbox,
    eventFilter,
    searchQuery,
    foldsWork,
  });

  const headerBar = (
    <TimelineHeaderBar
      headerTarget={headerTarget}
      headerLeft={headerLeft}
      headerRight={headerRight}
      loadedEntries={loadedEntries}
      totalEntries={totalEntries}
      transcriptSummary={transcriptSummary}
      showFilters={showFilters}
      hasActiveFilters={eventFilter !== "all" || Boolean(searchQuery.trim())}
      onToggleFilters={() => setFiltersExpanded((prev) => !prev)}
    />
  );

  const paneContent = (
    <div
      ref={paneRef}
      className={`timeline-pane${dock ? " timeline-pane--with-dock" : ""}`}
      data-testid="session-timeline-pane"
    >
      {headerTarget ? createPortal(headerBar, headerTarget) : headerBar}

      {showFilters ? (
        <TimelineFilterBar
          eventFilter={eventFilter}
          onEventFilterChange={setEventFilter}
          totalCount={items.length}
          messageCount={messageCount}
          toolCallCount={toolCallCount}
          searchQuery={searchQuery}
          onSearchQueryChange={setSearchQuery}
          debouncedSearch={debouncedSearch}
          filteredCount={filteredItems.length}
          searchCoversPreviewsOnly={searchCoversPreviewsOnly}
        />
      ) : null}

      <TimelineStatusRow
        outsideActiveCount={outsideActiveCount}
        abandonedEvents={abandonedEvents}
        showAbandonedBranches={showAbandonedBranches}
        onShowAbandonedBranchesChange={onShowAbandonedBranchesChange}
      />

      {topBanner}

      <div className="timeline-pane__body">
        <div
          ref={attachScrollContainer}
          className="timeline-pane__list timeline-events"
          data-testid="session-timeline-list"
        >
          {/* Older pages load ahead of the reader (useScrollToLoad); this row
              shows only when they reach the top first, or when loading stalled. */}
          {hasPreviousPage || isFetchingPreviousPage ? (
            <div className="timeline-pane__load-older" data-testid="session-timeline-load-older">
              {olderStalled && !isFetchingPreviousPage ? (
                <button type="button" className="timeline-pane__load-older-button" onClick={retryOlder}>
                  Load earlier messages
                </button>
              ) : isFetchingPreviousPage ? (
                <Spinner size="sm" />
              ) : null}
            </div>
          ) : null}
          {showScopedLoading ? (
            <EmptyState
              icon={<Spinner size="lg" />}
              title="Loading timeline..."
              description="Fetching the stitched thread timeline."
            />
          ) : showScopedError ? (
            <EmptyState
              variant="error"
              title="Couldn't load this conversation"
              description="Longhouse couldn't read this session's messages. Reload the page to try again."
              details={errorDetails(error)}
            />
          ) : emptyTimeline ? (
            <EmptyState
              title="No events"
              description={
                debouncedSearch.trim()
                  ? `No messages match "${debouncedSearch}".`
                  : eventFilter !== "all"
                    ? "No messages match the selected filter."
                    : controlOnly
                      ? "This live session is connected for control, but its provider does not expose transcript history yet."
                      : "This session has no recorded messages."
              }
            />
          ) : (
            // A plain block wrapper around just the rows (not the sentinel or
            // empty/loading states): the trace conductor is an absolutely positioned child of THIS
            // element rather than of the scrolling `.timeline-pane__list`
            // itself, because an absolutely positioned box sized off `top`/
            // `bottom` takes its height from its containing block's own laid
            // -out box — for a scroll container that's the visible clientHeight,
            // not the full scrollable content height, so the line only ever
            // covered the first screenful of a long transcript and vanished
            // once the view auto-scrolled to the bottom. This wrapper is a
            // normal (non-scrolling) block, so its height is the true content
            // height and the line spans the whole transcript.
            <>
              <div ref={setRowsElement} className="timeline-pane__rows">
                {builtTimeline?.rows}
              </div>
            </>
          )}
          {rail ? <div className="timeline-pane__rail-anchor">{rail}</div> : null}
        </div>
        {turnOverlay}
      </div>

      <TimelineJumpPill
        unreadCount={unreadCount}
        isScrolledAway={isScrolledAway}
        isSessionOpen={liveness?.facts?.disposition?.state === "open"}
        onJumpToBottom={handleJumpToBottom}
      />

      {dock ? <div ref={dockRef} className="timeline-pane__dock">{dock}</div> : null}
    </div>
  );

  const livePane = <TimelineLivenessProvider value={livenessValue}>{paneContent}</TimelineLivenessProvider>;

  // Keep `.timeline-pane-shell` mounted unconditionally so toggling `outline`
  // (Pin/Unpin or turn count crossing 2) never changes the root element type
  // and never remounts the transcript scroller or SessionChat composer draft.
  return (
    <div className="timeline-pane-shell" data-testid="session-timeline-shell">
      {livePane}
      {outline}
    </div>
  );
});
