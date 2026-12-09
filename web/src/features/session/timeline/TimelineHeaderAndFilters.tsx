import type { ReactNode } from "react";
import { FunnelIcon } from "@/shared/ui/icons";
import type { EventFilter } from "./timelineHelpers";

export function TimelineHeaderBar({
  headerTarget,
  headerLeft,
  headerState,
  headerRight,
  loadedEntries,
  totalEntries,
  transcriptSummary,
  showFilters,
  hasActiveFilters,
  onToggleFilters,
}: {
  headerTarget: HTMLElement | null;
  headerLeft?: ReactNode;
  headerState?: ReactNode;
  headerRight?: ReactNode;
  loadedEntries: number;
  totalEntries: number;
  transcriptSummary: string | null;
  showFilters: boolean;
  hasActiveFilters: boolean;
  onToggleFilters: () => void;
}) {
  return (
    <div
      className={`timeline-pane__header timeline-header${headerTarget ? " timeline-pane__header--app-bar" : ""}`}
      data-testid="session-timeline-header"
    >
      <div className="timeline-pane__header-main">
        {headerLeft}
        <div className="timeline-pane__title-group">
          {/* Counts now live in the header's identity sentence; this stays
              in the DOM (hidden) so pagination state is still testable. */}
          <div
            className="timeline-pane__summary sr-only"
            data-testid="session-timeline-summary"
            data-loaded-entries={loadedEntries}
            data-total-entries={totalEntries}
          >
            {transcriptSummary}
          </div>
        </div>
      </div>
      <div className="timeline-pane__header-right">
        {headerState}
        <button
          type="button"
          className={`timeline-pane__filter-toggle${showFilters ? " is-active" : ""}`}
          onClick={onToggleFilters}
          aria-label="Toggle filters"
          title="Toggle filters and search"
        >
          <FunnelIcon width={14} height={14} />
          {hasActiveFilters ? (
            <span className="timeline-pane__filter-toggle-dot" />
          ) : null}
        </button>
        {headerRight}
      </div>
    </div>
  );
}

export function TimelineFilterBar({
  eventFilter,
  onEventFilterChange,
  totalCount,
  messageCount,
  toolCallCount,
  searchQuery,
  onSearchQueryChange,
  debouncedSearch,
  filteredCount,
  searchCoversPreviewsOnly,
}: {
  eventFilter: EventFilter;
  onEventFilterChange: (filter: EventFilter) => void;
  totalCount: number;
  messageCount: number;
  toolCallCount: number;
  searchQuery: string;
  onSearchQueryChange: (query: string) => void;
  debouncedSearch: string;
  filteredCount: number;
  searchCoversPreviewsOnly: boolean;
}) {
  return (
    <div className="timeline-pane__header-expandable" data-testid="session-timeline-filters">
      <div className="timeline-pane__filters">
        <button
          type="button"
          className={`timeline-pane__filter${eventFilter === "all" ? " is-active" : ""}`}
          onClick={() => onEventFilterChange("all")}
        >
          All ({totalCount})
        </button>
        <button
          type="button"
          className={`timeline-pane__filter${eventFilter === "messages" ? " is-active" : ""}`}
          onClick={() => onEventFilterChange("messages")}
        >
          Messages ({messageCount})
        </button>
        <button
          type="button"
          className={`timeline-pane__filter${eventFilter === "tools" ? " is-active" : ""}`}
          onClick={() => onEventFilterChange("tools")}
        >
          Tools ({toolCallCount})
        </button>
      </div>
      <div className="timeline-pane__header-actions">
        {debouncedSearch.trim() ? (
          <div className="timeline-pane__match-count">
            {filteredCount} match{filteredCount === 1 ? "" : "es"}
            {searchCoversPreviewsOnly ? (
              <span data-testid="search-preview-note"> · long tool calls searched by their preview</span>
            ) : null}
          </div>
        ) : null}
        <div className="timeline-pane__search">
          <input
            type="text"
            className="timeline-pane__search-input"
            placeholder="Search messages..."
            value={searchQuery}
            onChange={(event) => onSearchQueryChange(event.target.value)}
          />
        </div>
      </div>
    </div>
  );
}

export function TimelineStatusRow({
  outsideActiveCount,
  abandonedEvents,
  showAbandonedBranches,
  onShowAbandonedBranchesChange,
}: {
  outsideActiveCount: number;
  abandonedEvents: number;
  showAbandonedBranches: boolean;
  onShowAbandonedBranchesChange: (show: boolean) => void;
}) {
  if (outsideActiveCount <= 0 && abandonedEvents <= 0) return null;
  return (
    <div className="timeline-pane__status-row">
      {outsideActiveCount > 0 ? (
        <span className="timeline-pane__status-chip timeline-pane__status-chip--warning">
          {outsideActiveCount} outside active context
        </span>
      ) : null}
      {abandonedEvents > 0 ? (
        <button
          type="button"
          className="timeline-pane__status-chip"
          onClick={() => onShowAbandonedBranchesChange(!showAbandonedBranches)}
        >
          {showAbandonedBranches
            ? "Hide abandoned branches"
            : `${abandonedEvents} events from abandoned branches hidden · Show`}
        </button>
      ) : null}
    </div>
  );
}

export function TimelineJumpPill({
  unreadCount,
  isScrolledAway,
  isSessionOpen,
  onJumpToBottom,
}: {
  unreadCount: number;
  isScrolledAway: boolean;
  isSessionOpen: boolean;
  onJumpToBottom: () => void;
}) {
  if (unreadCount > 0) {
    return (
      <button
        type="button"
        className="timeline-pane__unread-pill"
        data-testid="timeline-unread-pill"
        onClick={onJumpToBottom}
      >
        ↓ {unreadCount} new
      </button>
    );
  }
  if (isScrolledAway && isSessionOpen) {
    return (
      <button
        type="button"
        className="timeline-pane__unread-pill timeline-pane__unread-pill--jump"
        data-testid="timeline-jump-live-pill"
        onClick={onJumpToBottom}
      >
        ↓ Jump to live
      </button>
    );
  }
  return null;
}
