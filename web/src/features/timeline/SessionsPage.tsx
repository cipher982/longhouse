/**
 * TimelinePage - Browse agent sessions shipped via the shipper
 *
 * Features:
 * - Inbox layout grouped by repo (Active above, Closed below)
 * - Filter by project, provider, date range (dynamic from API)
 * - Search sessions by content
 * - Live updates via timeline stream with slow reconciliation
 * - Pagination with "Load More"
 * - Click to view session details
 */

import { useState, useEffect, useMemo, useCallback, useRef } from "react";
import { useNavigate, useSearchParams, useLocation } from "react-router";
import { useQueryClient } from "@tanstack/react-query";
import { toast } from "react-hot-toast";
import {
  agentSessionWorkspaceQueryOptions,
  useAgentSessions,
  useAgentFilters,
} from "@/shared/api/useAgentSessions";
import { isTransientCatalogError } from "@/shared/api/catalogRetry";
import { useDocumentVisible } from "@/shared/hooks/useDocumentVisible";
import { useResumeRevalidation } from "@/shared/hooks/useResumeRevalidation";
import { useWallClock } from "@/shared/hooks/useWallClock";
import { useActivityExpiryClock } from "@/shared/hooks/useActivityExpiryClock";
import { useTimelineSessionStream } from "./useTimelineSessionStream";
import { useTimelinePaintCommit } from "./timelinePaintBeacon";
import { plural } from "@/shared/lib/plural";
import { useReadinessFlag } from "@/shared/lib/readiness-contract";
import {
  type AgentSessionFilters,
  type TimelineSessionCard,
} from "@/shared/api/agents";
import {
  Button,
  EmptyState,
  PageShell,
  Spinner,
  Input,
} from "@/shared/ui";
import { useDebouncedValue } from "@/shared/hooks/useDebouncedValue";
import { RecallPanel } from "./RecallPanel";
import { TimelineInbox } from "./TimelineInbox";
import { InboxTuner } from "./InboxTuner";
import { FilterChip, FilterPopover } from "./SessionsFilter";
import { NEW_SESSION_PATH } from "@/features/launch/newSessionPath";
import ConnectMachine from "@/features/machines/ConnectMachine";
import ImportPanel, { INDEX_PAUSED_TEXT } from "@/features/machines/ImportPanel";
import SyncStoppedNotice from "@/features/machines/SyncStoppedNotice";
import { Sparkline } from "@/shared/instruments/Sparkline";
import { bucketTimestamps } from "@/shared/instruments/activityBuckets";
import { buildSessionDetailPath } from "@/shared/session/sessionLabels";
import {
  type SortOrder,
  type SessionsUrlState,
  readSessionsUrlState,
  buildSessionsSearchParams,
} from "./sessionsUrlState";
import "./sessions.css";
import "./inbox.css";
import { errorDetails } from "@/shared/ui/errorDetails";

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const PAGE_SIZE = 50;
const ALL_HISTORY_DAYS_BACK = 3650;
const DEFAULT_WINDOW_DAYS = 14;
// The timeline API caps `limit` at 100 and readSessionsUrlState clamps to it,
// so "Load More" can't page past 100. Keep this in sync with that clamp and the
// API cap so the button hides instead of dead-ending.
const MAX_SESSION_LIMIT = 100;
const TIMELINE_RECONCILIATION_MS = 120_000;
const DEFAULT_SORT_ORDER = "relevant";
const SESSION_WORKSPACE_PREFETCH_LIMIT = 200;
const SESSION_CARD_SCROLL_SUPPRESSION_MS = 250;

// ---------------------------------------------------------------------------
// Main Component
// ---------------------------------------------------------------------------

export default function SessionsPage() {
  const navigate = useNavigate();
  const location = useLocation();
  const [searchParams, setSearchParams] = useSearchParams();
  const urlState = useMemo(() => readSessionsUrlState(searchParams), [searchParams]);
  const {
    project,
    provider,
    deviceId,
    hideAutonomous,
    includeHidden,
    daysBack,
    searchQuery,
    aiSearch,
    sortOrder,
    limit,
  } = urlState;

  const updateUrlState = useCallback(
    (updater: SessionsUrlState | Partial<SessionsUrlState> | ((prev: SessionsUrlState) => SessionsUrlState)) => {
      const previous = readSessionsUrlState(searchParams);
      const next =
        typeof updater === "function"
          ? updater(previous)
          : {
              ...previous,
              ...updater,
            };
      setSearchParams(buildSessionsSearchParams(next), { replace: true });
    },
    [searchParams, setSearchParams]
  );

  const updateFilterState = useCallback(
    (patch: Partial<SessionsUrlState> | ((prev: SessionsUrlState) => SessionsUrlState)) => {
      updateUrlState((previous) => {
        const next =
          typeof patch === "function"
            ? patch(previous)
            : {
                ...previous,
                ...patch,
              };
        return {
          ...next,
          limit: PAGE_SIZE,
        };
      });
    },
    [updateUrlState]
  );

  const [popoverOpen, setPopoverOpen] = useState(false);
  const filterBtnRef = useRef<HTMLButtonElement>(null);
  const [recallOpen, setRecallOpen] = useState(false);
  const queryClient = useQueryClient();
  const prefetchedSessionIdsRef = useRef<Set<string>>(new Set());
  const lastTimelineScrollAtRef = useRef(0);
  // Fetch dynamic filter options
  const { data: filtersData, isLoading: filtersLoading } = useAgentFilters(
    daysBack,
    popoverOpen,
    includeHidden
  );
  const projectOptions = filtersData?.projects || [];
  const providerOptions = filtersData?.providers || [];
  const machineOptions = filtersData?.machines || [];
  const handleProjectChange = useCallback(
    (value: string) => updateFilterState({ project: value }),
    [updateFilterState]
  );
  const handleProviderChange = useCallback(
    (value: string) => updateFilterState({ provider: value }),
    [updateFilterState]
  );
  const handleDeviceIdChange = useCallback(
    (value: string) => updateFilterState({ deviceId: value }),
    [updateFilterState]
  );
  const handleDaysBackChange = useCallback(
    (value: number | null) => updateFilterState({ daysBack: value }),
    [updateFilterState]
  );
  const handleHideAutonomousChange = useCallback(
    (value: boolean) => updateFilterState({ hideAutonomous: value }),
    [updateFilterState]
  );
  const handleIncludeHiddenChange = useCallback(
    (value: boolean) => updateFilterState({ includeHidden: value }),
    [updateFilterState]
  );
  const handleSearchQueryChange = useCallback(
    (value: string) => {
      updateFilterState((previous) => ({
        ...previous,
        searchQuery: value,
        sortOrder: value ? previous.sortOrder : DEFAULT_SORT_ORDER,
      }));
    },
    [updateFilterState]
  );
  const handleAiSearchToggle = useCallback(
    () => updateFilterState((previous) => ({ ...previous, aiSearch: !previous.aiSearch })),
    [updateFilterState]
  );
  const handleSortOrderChange = useCallback(
    (value: SortOrder) => updateFilterState({ sortOrder: value }),
    [updateFilterState]
  );

  const documentVisible = useDocumentVisible();
  const wallNowMs = useWallClock(documentVisible, 60_000);
  const debouncedQuery = useDebouncedValue(searchQuery, aiSearch ? 700 : 300);
  const aiSearchPending = aiSearch && searchQuery !== debouncedQuery;

  // The server's default listing covers only the last 14 days. When that window
  // is empty on an unfiltered timeline, ask once more for all history so older
  // imported sessions show up instead of the "connect a machine" empty state.
  const [widenedToAllHistory, setWidenedToAllHistory] = useState(false);

  // Build filters — mode and sort are passed through to the backend.
  // Hybrid mode sends a single request; the backend handles RRF fusion.
  const filters: AgentSessionFilters = useMemo(
    () => ({
      project: project || undefined,
      provider: provider || undefined,
      device_id: deviceId || undefined,
      // null (no explicit range) is omitted here rather than defaulted: the
      // server searches all indexed history for a query with no range named,
      // and keeps its own recent-window default for a plain listing.
      days_back:
        daysBack ??
        (widenedToAllHistory && !project && !provider && !deviceId && !debouncedQuery && !includeHidden
          ? ALL_HISTORY_DAYS_BACK
          : undefined),
      query: debouncedQuery || undefined,
      limit,
      mode: aiSearch ? "hybrid" : undefined,
      sort: debouncedQuery ? (sortOrder === "recent" ? "recency" : "relevance") : undefined,
      hide_autonomous: hideAutonomous ? undefined : false,
      include_hidden: includeHidden ? true : undefined,
    }),
    [project, provider, deviceId, daysBack, widenedToAllHistory, debouncedQuery, limit, aiSearch, sortOrder, hideAutonomous, includeHidden]
  );

  const timelineStreamEligible = !debouncedQuery && !aiSearch && typeof EventSource !== "undefined";
  const timelineStreamBootstrapKeysRef = useRef<Set<string>>(new Set());
  const timelineStreamBootstrapKey = useMemo(() => JSON.stringify(filters), [filters]);

  // Single unified query — use SSE for live rows and keep a slow polling backstop.
  // Search results never poll: a re-run reorders the list under someone reading it.
  const timelineResult = useAgentSessions(filters, {
    refetchInterval: timelineStreamEligible
      ? TIMELINE_RECONCILIATION_MS
      : debouncedQuery
      ? false
      : (query) => {
          const pendingSessions = query.state.data?.sessions?.some(
            (session) => !session.head.summary_title && !session.head.summary
          );
          return pendingSessions ? 3_000 : 30_000;
        },
  });
  const data = timelineResult.data;
  const isLoading = timelineResult.isLoading;
  const error = timelineResult.error;
  // A catalog that is still starting is a wait, not a failure: React Query keeps
  // asking on Retry-After's pace and the error stays unset until it gives up.
  const catchingUp = isTransientCatalogError(error ?? timelineResult.failureReason);
  const refetch = timelineResult.refetch;
  const resumeRevalidating = useResumeRevalidation(documentVisible, refetch, {
    enabled: !isLoading && !!data,
  });
  // Connected while hidden too: the app-wide attention cue reads this list,
  // and each wake re-reads only the sessions it names.
  const timelineStreamEnabled = timelineStreamEligible && !isLoading && !!data;
  const skipInitialTimelineReplay =
    timelineStreamEnabled &&
    !timelineStreamBootstrapKeysRef.current.has(timelineStreamBootstrapKey) &&
    (data?.sessions.length ?? 0) > 0;

  useEffect(() => {
    if (!timelineStreamEnabled) {
      return;
    }
    timelineStreamBootstrapKeysRef.current.add(timelineStreamBootstrapKey);
  }, [timelineStreamBootstrapKey, timelineStreamEnabled]);

  const sessions = useMemo(() => data?.sessions || [], [data?.sessions]);
  // Working state goes out when its evidence window does, not at the next minute.
  const relativeNowMs = Math.max(wallNowMs, useActivityExpiryClock(data?.sessions));
  // Phase 4 (Instruments): activity sparkline beside search, bucketed from
  // the loaded sessions' last_activity_at — no extra fetch.
  const activityBuckets = useMemo(
    () =>
      bucketTimestamps(
        sessions.map((card) => card.head.last_activity_at),
        { nowMs: relativeNowMs, windowMinutes: 60, bucketMinutes: 5 },
      ),
    [sessions, relativeNowMs],
  );
  const hasActivitySparkline = activityBuckets.filter((value) => value > 0).length >= 2;
  const total = data?.total || 0;
  const hasRealSessions = data?.has_real_sessions ?? true;
  const groupedQueryMode = data?.query_grouping_mode === "grouped_results";
  // A partial answer is a fact about the result, not a detail: without this the
  // AI toggle keeps claiming meaning search while showing keyword matches.
  const denseLaneDegraded = aiSearch && (data?.degraded ?? []).some((failure) => failure.lane === "dense");
  // The keyword walk stopped at its time budget: the rows are the best of the
  // newest matches it reached, so an empty or short list is not "no match".
  const searchCutShort = (data?.degraded ?? []).some((failure) => failure.code === "search_cut_short");
  const searchCoverage = data?.coverage;
  const searchIndexRebuilding = searchCoverage?.complete === false;
  // Non-grouped browse is capped at MAX_SESSION_LIMIT by the API; once we've
  // loaded that many, hide "Load More" rather than dead-ending (the click would
  // clamp back to the same limit and fetch nothing new).
  // Both modes are capped at MAX_SESSION_LIMIT by the API; once limit hits the
  // cap, "Load More" can't fetch more, so hide it instead of dead-ending.
  const belowLimitCap = urlState.limit < MAX_SESSION_LIMIT;
  const hasMore = groupedQueryMode
    ? (data?.query_grouping_has_more ?? false) && belowLimitCap
    : sessions.length < total && belowLimitCap;

  useTimelineSessionStream(filters, {
    enabled: timelineStreamEnabled,
    skipInitialReplay: skipInitialTimelineReplay,
    paintView: "timeline",
  });
  useTimelinePaintCommit("timeline", timelineResult.data);

  const threadCards = sessions;

  // PageShell owns scroll detection and CSS class toggling; we only track the
  // timestamp here to gate hover-prefetch intent.
  const handleScrollActivity = useCallback(() => {
    lastTimelineScrollAtRef.current = performance.now();
  }, []);

  const allowHoverPrefetch = useCallback(() => {
    return performance.now() - lastTimelineScrollAtRef.current > SESSION_CARD_SCROLL_SUPPRESSION_MS;
  }, []);

  const prefetchSessionWorkspace = useCallback((sessionId: string | null) => {
    if (!sessionId || prefetchedSessionIdsRef.current.has(sessionId)) {
      return;
    }

    prefetchedSessionIdsRef.current.add(sessionId);
    void queryClient
      .prefetchQuery(
        agentSessionWorkspaceQueryOptions(sessionId, {
          limit: SESSION_WORKSPACE_PREFETCH_LIMIT,
          branch_mode: "head",
        }),
      )
      .catch(() => {
        prefetchedSessionIdsRef.current.delete(sessionId);
      });
  }, [queryClient]);

  const handleSessionPrefetch = useCallback((thread: TimelineSessionCard) => {
    prefetchSessionWorkspace(thread.head.id);
  }, [prefetchSessionWorkspace]);

  const headerActions = (
    <div className="sessions-header-actions">
      {threadCards.length > 0 && (
        <span className="sessions-header-count">
          {plural(threadCards.length, groupedQueryMode ? "result" : "session")}
        </span>
      )}
      <Button
        variant="primary"
        size="sm"
        onClick={() => navigate(NEW_SESSION_PATH, { state: { from: location.pathname + location.search } })}
        data-testid="sessions-start-session"
      >
        New session
      </Button>
    </div>
  );

  // Handle session click - preserve current filters in location state
  const handleSessionClick = useCallback((thread: TimelineSessionCard) => {
    const session = thread.head;
    navigate(buildSessionDetailPath(session, session.match_event_id), {
      state: { from: location.pathname + location.search },
    });
  }, [navigate, location]);

  // Load more sessions
  const handleLoadMore = useCallback(() => {
    updateUrlState((previous) => ({
      ...previous,
      limit: Math.min(previous.limit + PAGE_SIZE, MAX_SESSION_LIMIT),
    }));
  }, [updateUrlState]);

  // Clear filters
  const handleClearFilters = useCallback(() => {
    updateUrlState({
      project: "",
      provider: "",
      deviceId: "",
      hideAutonomous: true,
      includeHidden: false,
      daysBack: null,
      searchQuery: "",
      aiSearch: false,
      sortOrder: DEFAULT_SORT_ORDER,
      limit: PAGE_SIZE,
    });
    setPopoverOpen(false);
  }, [updateUrlState]);

  const hasFilters = !!(project || provider || deviceId || daysBack !== null || searchQuery || includeHidden);
  const defaultWindowEmpty =
    !widenedToAllHistory && !hasFilters && !isLoading && !!data && !timelineResult.isPlaceholderData && sessions.length === 0;
  // Only while everything shown really is older than the default window.
  const olderCutoffMs = Date.now() - DEFAULT_WINDOW_DAYS * 86_400_000;
  const showingOlderHistory =
    widenedToAllHistory &&
    !hasFilters &&
    sessions.length > 0 &&
    sessions.every((session) => Date.parse(session.head.last_activity_at ?? session.head.started_at ?? "") < olderCutoffMs);
  // Widening is in flight: neither the empty state nor an empty list yet.
  const wideningPending = (defaultWindowEmpty || (widenedToAllHistory && !hasFilters && timelineResult.isPlaceholderData)) &&
    sessions.length === 0;
  const showGuidedEmptyState = sessions.length === 0 && !hasFilters && !wideningPending;

  useEffect(() => {
    if (defaultWindowEmpty) setWidenedToAllHistory(true);
  }, [defaultWindowEmpty]);

  // Count active non-default filters (for badge)
  const activeFilterCount = [
    project,
    provider,
    deviceId,
    daysBack !== null ? "active" : "",
    !hideAutonomous ? "active" : "",
    includeHidden ? "active" : "",
  ].filter(Boolean).length;

  // Ready signal for E2E
  useReadinessFlag({ ready: !isLoading && !wideningPending, screenshotReady: !isLoading && !wideningPending });

  // Loading state
  if ((isLoading || wideningPending) && sessions.length === 0) {
    return (
      <PageShell size="wide" className="sessions-page-container" onScrollActivity={handleScrollActivity}>
        <EmptyState
          icon={<Spinner size="lg" />}
          title={catchingUp ? "Catching up" : "Loading timeline..."}
          description={
            catchingUp
              ? "Longhouse is still starting. Your sessions appear here as soon as it answers."
              : "Fetching your timeline sessions."
          }
        />
      </PageShell>
    );
  }

  // Error state — full-page only when there's no cached data to fall back on
  if (error && sessions.length === 0 && !catchingUp) {
    return (
      <PageShell size="wide" className="sessions-page-container" onScrollActivity={handleScrollActivity}>
        <EmptyState
          variant="error"
          title="Couldn't load your sessions"
          description="Longhouse couldn't read your session list. Try again. If it keeps happening, the details below help us find the cause."
          action={
            <Button variant="primary" onClick={() => refetch()}>
              Try again
            </Button>
          }
          details={errorDetails(error)}
        />
      </PageShell>
    );
  }

  // Hero empty state — no sessions, no filters: show full-viewport centered CTA
  if (showGuidedEmptyState) {
    return (
      <PageShell size="wide" className="sessions-page-container" onScrollActivity={handleScrollActivity}>
        <div className="sessions-hero-empty">
          <EmptyState
            title="Connect your first machine"
            description="Longhouse gathers the coding agent sessions from your machines in one place. Connect one to start."
          />
          <div className="sessions-guided-steps">
            <ConnectMachine />
          </div>
          <div className="sessions-guided-actions">
            <Button
              variant="ghost"
              size="sm"
              onClick={() => navigate(NEW_SESSION_PATH)}
              data-testid="timeline-empty-start-session"
            >
              Machine already connected? Start a session
            </Button>
          </div>
        </div>
      </PageShell>
    );
  }

  return (
    <PageShell size="wide" className="sessions-page-container" onScrollActivity={handleScrollActivity}>
      <div className="sessions-page">
        {catchingUp && sessions.length > 0 && (
          <div className="sessions-stale-banner" role="status" data-testid="sessions-catching-up">
            <span>Catching up. This is the list from before the restart, and it refreshes on its own.</span>
            <button type="button" className="sessions-stale-retry" onClick={() => refetch()}>
              Check now
            </button>
          </div>
        )}

        {error && !catchingUp && sessions.length > 0 && (
          <div className="sessions-stale-banner" role="status">
            <span>Couldn't refresh. Showing the last list that loaded.</span>
            <button type="button" className="sessions-stale-retry" onClick={() => refetch()}>
              Retry
            </button>
          </div>
        )}

        {showingOlderHistory && (
          <div className="sessions-llm-hint" role="status" data-testid="sessions-older-history-notice">
            Nothing in the last 14 days. Showing your most recent sessions.
          </div>
        )}

        {!hasRealSessions && sessions.length > 0 && !hasFilters && (
          <div className="sessions-demo-banner">
            <span>These are demo sessions.</span>{" "}
            <span>
              Connect a machine on the Machines page to see your own sessions here.
            </span>
          </div>
        )}

        {denseLaneDegraded && (
          <div className="sessions-llm-hint">
            Meaning search is unavailable, so these results are keyword matches.
          </div>
        )}

        {searchCutShort && (
          <div className="sessions-llm-hint" role="status">
            Search was cut short before it reached every match. Try again.
          </div>
        )}

        {searchCoverage?.paused ? (
          <div className="sessions-llm-hint" role="status" data-testid="search-index-paused">
            {INDEX_PAUSED_TEXT}
          </div>
        ) : (
          searchIndexRebuilding && (
            <div className="sessions-llm-hint" role="status">
              Search index rebuilding: {searchCoverage.indexed_sessions} of {plural(searchCoverage.expected_sessions, "session")} indexed
            </div>
          )
        )}

        <ImportPanel variant="inline" />
        <SyncStoppedNotice />

        {/* Compact Toolbar */}
        <div className="sessions-toolbar">
          <div className="sessions-search-row">
            <Input
              type="search"
              placeholder="Search sessions"
              value={searchQuery}
              onChange={(e) => handleSearchQueryChange(e.target.value)}
              className="sessions-search-input"
            />
            <button
              type="button"
              className={`sessions-ai-toggle${aiSearch ? " sessions-ai-toggle--active" : ""}`}
              onClick={handleAiSearchToggle}
              aria-pressed={aiSearch}
              title={
                aiSearch
                  ? denseLaneDegraded
                    ? "AI search is unavailable, so these are keyword matches"
                    : "AI search is on: finds sessions by meaning (slower)"
                  : "AI search: find sessions by meaning instead of exact words"
              }
            >
              {aiSearch && (isLoading || aiSearchPending) ? (
                <Spinner size="sm" />
              ) : (
                <svg
                  xmlns="http://www.w3.org/2000/svg"
                  width="14"
                  height="14"
                  viewBox="0 0 24 24"
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="2"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                  aria-hidden="true"
                >
                  <path d="M9.937 15.5A2 2 0 0 0 8.5 14.063l-6.135-1.582a.5.5 0 0 1 0-.962L8.5 9.936A2 2 0 0 0 9.937 8.5l1.582-6.135a.5.5 0 0 1 .963 0L14.063 8.5A2 2 0 0 0 15.5 9.937l6.135 1.581a.5.5 0 0 1 0 .964L15.5 14.063a2 2 0 0 0-1.437 1.437l-1.582 6.135a.5.5 0 0 1-.963 0z" />
                  <path d="M20 3v4" />
                  <path d="M22 5h-4" />
                  <path d="M4 17v2" />
                  <path d="M5 18H3" />
                </svg>
              )}
              <span className="sessions-ai-toggle-label">AI</span>
            </button>
            {debouncedQuery && (
              <div
                className="sessions-search-mode sessions-sort-toggle"
                role="radiogroup"
                aria-label="Sort order"
                onKeyDown={(e) => {
                  const orders: Array<"relevant" | "recent"> = ["relevant", "recent"];
                  const idx = orders.indexOf(sortOrder);
                  if (e.key === "ArrowLeft" || e.key === "ArrowUp") {
                    e.preventDefault();
                    handleSortOrderChange(orders[(idx - 1 + orders.length) % orders.length]);
                  }
                  if (e.key === "ArrowRight" || e.key === "ArrowDown") {
                    e.preventDefault();
                    handleSortOrderChange(orders[(idx + 1) % orders.length]);
                  }
                  requestAnimationFrame(() => {
                    const active = e.currentTarget.querySelector<HTMLButtonElement>('[aria-checked="true"]');
                    active?.focus();
                  });
                }}
              >
                <button
                  type="button"
                  role="radio"
                  aria-checked={sortOrder === "relevant"}
                  tabIndex={sortOrder === "relevant" ? 0 : -1}
                  className={`sessions-mode-btn${sortOrder === "relevant" ? " sessions-mode-btn--active" : ""}`}
                  onClick={() => handleSortOrderChange("relevant")}
                  title="Sort by relevance to your query"
                >
                  Relevant
                </button>
                <button
                  type="button"
                  role="radio"
                  aria-checked={sortOrder === "recent"}
                  tabIndex={sortOrder === "recent" ? 0 : -1}
                  className={`sessions-mode-btn${sortOrder === "recent" ? " sessions-mode-btn--active" : ""}`}
                  onClick={() => handleSortOrderChange("recent")}
                  title="Sort by most recent activity"
                >
                  Recent
                </button>
              </div>
            )}
          </div>

          {/* Active filter chips */}
          {(provider || deviceId || project || daysBack !== null || debouncedQuery || !hideAutonomous || includeHidden) && (
            <div className="sessions-filter-chips">
              {provider && <FilterChip label={provider} onDismiss={() => handleProviderChange("")} />}
              {deviceId && <FilterChip label={deviceId} onDismiss={() => handleDeviceIdChange("")} />}
              {project && <FilterChip label={project} onDismiss={() => handleProjectChange("")} />}
              {/* With a query, scope is always visible: "All time" by default
                  (nothing to clear back to — it already is the default), or
                  the narrowed range if one was explicitly picked. Without a
                  query this is the ordinary listing-window chip, shown only
                  when it deviates from the server's own default. */}
              {debouncedQuery ? (
                <FilterChip
                  label={daysBack !== null ? `${daysBack}d` : "All time"}
                  onDismiss={daysBack !== null ? () => handleDaysBackChange(null) : undefined}
                />
              ) : (
                daysBack !== null && (
                  <FilterChip label={`${daysBack}d`} onDismiss={() => handleDaysBackChange(null)} />
                )
              )}
              {!hideAutonomous && <FilterChip label="show auto" onDismiss={() => handleHideAutonomousChange(true)} />}
              {includeHidden && <FilterChip label="view all" onDismiss={() => handleIncludeHiddenChange(false)} />}
            </div>
          )}

          <div className="sessions-toolbar-actions">
            {headerActions}
            {hasFilters ? (
              <Button variant="ghost" size="sm" onClick={handleClearFilters}>
                Clear
              </Button>
            ) : null}
            {hasActivitySparkline ? (
              <span className="instrument-sparkline-label">
                <Sparkline
                  data={activityBuckets}
                  width={120}
                  height={20}
                  live={activityBuckets[activityBuckets.length - 1] > 0}
                />
                activity, last hour
              </span>
            ) : null}
            <button
              type="button"
              className={`sessions-filter-toggle sessions-recall-toggle${recallOpen ? " sessions-filter-toggle--open" : ""}`}
              onClick={() => setRecallOpen((v) => !v)}
              aria-expanded={recallOpen}
              aria-controls="recall-panel"
              aria-label="Recall: search inside conversations by meaning"
              data-testid="recall-toggle"
              title="Search inside conversations by meaning"
            >
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                <circle cx="11" cy="11" r="8" />
                <path d="M11 8v3l2 2" />
                <line x1="21" y1="21" x2="16.65" y2="16.65" />
              </svg>
              <span>Recall</span>
            </button>
            <button
              ref={filterBtnRef}
              type="button"
              className={`sessions-filter-toggle${popoverOpen ? " sessions-filter-toggle--open" : ""}`}
              onClick={() => setPopoverOpen((v) => !v)}
              aria-expanded={popoverOpen}
              aria-controls="filter-panel"
              aria-label={`Filters${activeFilterCount > 0 ? ` (${activeFilterCount} active)` : ""}`}
            >
              <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
                <line x1="4" y1="6" x2="20" y2="6" />
                <line x1="8" y1="12" x2="20" y2="12" />
                <line x1="12" y1="18" x2="20" y2="18" />
              </svg>
              {activeFilterCount > 0 && (
                <span className="sessions-filter-badge">{activeFilterCount}</span>
              )}
            </button>
          </div>
        </div>

        {/* Filter Popover */}
        {popoverOpen && (
          <FilterPopover
            anchorRef={filterBtnRef}
            onClose={() => setPopoverOpen(false)}
            project={project} setProject={handleProjectChange} projectOptions={projectOptions}
            provider={provider} setProvider={handleProviderChange} providerOptions={providerOptions}
            deviceId={deviceId} setDeviceId={handleDeviceIdChange} machineOptions={machineOptions}
            daysBack={daysBack} setDaysBack={handleDaysBackChange}
            filtersLoading={filtersLoading}
            includeHidden={includeHidden} setIncludeHidden={handleIncludeHiddenChange}
          />
        )}

        {/* Recall Panel */}
        {recallOpen && (
          <div id="recall-panel" role="region" aria-label="Recall search">
            <RecallPanel project={project || undefined} provider={provider || undefined} />
          </div>
        )}

        {/* Timeline Inbox */}
        {threadCards.length === 0 ? (
          <EmptyState
            title={searchCutShort ? "No matches in what the search reached. It was cut short; try again." : searchIndexRebuilding ? `No matches yet. The search index is rebuilding (${searchCoverage.indexed_sessions} of ${plural(searchCoverage.expected_sessions, "session")}).` : "No sessions found"}
            description={
              hasFilters
                ? "Try adjusting your filters or search query."
                : "Sessions appear here as your machines upload them."
            }
            action={
              hasFilters ? (
                <Button variant="secondary" onClick={handleClearFilters}>
                  Clear Filters
                </Button>
              ) : undefined
            }
          />
        ) : (
          <TimelineInbox
            sessions={threadCards}
            onSessionClick={handleSessionClick}
            onSessionPrefetch={handleSessionPrefetch}
            allowHoverPrefetch={allowHoverPrefetch}
            relativeNowMs={relativeNowMs}
            highlightQuery={debouncedQuery}
            revalidating={resumeRevalidating}
          />
        )}

        {/* Footer with count and load more */}
        {total > 0 && (
          <div className="sessions-footer">
            <span className="sessions-count">
              {groupedQueryMode
                ? `Showing ${plural(threadCards.length, "result")} from ${plural(total, "matching session")}`
                : `Showing ${threadCards.length} of ${plural(total, "session")}`}
            </span>
            {hasMore && (
              <Button
                variant="secondary"
                size="sm"
                onClick={handleLoadMore}
                disabled={isLoading}
              >
                {isLoading ? "Loading..." : "Load More"}
              </Button>
            )}
          </div>
        )}
      </div>
      <InboxTuner />
    </PageShell>
  );
}
