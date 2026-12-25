/**
 * React Query hooks for Longhouse agent session data.
 *
 * Used by the Session Picker modal and other session UIs.
 */

import { useQuery, keepPreviousData, type UseQueryOptions } from "@tanstack/react-query";
import {
  fetchAgentSessions,
  nudgeEventStreams,
  fetchAgentSessionWorkspace,
  fetchAgentFilters,
  fetchRecall,
  fetchRecallContext,
  type AgentSessionFilters,
  type TimelineSessionsListResponse,
  type AgentSessionWorkspaceResponse,
  type AgentFiltersResponse,
  type RecallFilters,
  type RecallResponse,
  type RecallContextResponse,
} from "./index";
import { retryDelayAcrossRestart, shouldRetryAcrossRestart } from "./catalogRetry";

/**
 * Hook to fetch sessions for the timeline page.
 */
type AgentSessionsQueryOptions = Pick<
  UseQueryOptions<TimelineSessionsListResponse>,
  "enabled" | "refetchInterval"
>;

export function useAgentSessions(
  filters: AgentSessionFilters = {},
  options: AgentSessionsQueryOptions = {}
) {
  return useQuery<TimelineSessionsListResponse>({
    queryKey: ["agent-sessions", filters],
    queryFn: async ({ signal }) => {
      const list = await fetchAgentSessions(filters, signal);
      // The server answered: a stream still waiting out a backoff grown during
      // the outage connects now.
      nudgeEventStreams();
      return list;
    },
    meta: { apiHealth: true },
    // The list outlasts a restart: a catalog that is still starting answers 503
    // with Retry-After, and the page keeps its rows and asks again on that pace.
    retry: shouldRetryAcrossRestart,
    retryDelay: retryDelayAcrossRestart,
    enabled: options.enabled !== false,
    refetchInterval: options.refetchInterval,
    staleTime: 30_000,
    gcTime: 5 * 60_000,
    placeholderData: keepPreviousData,
  });
}

type AgentSessionWorkspaceQueryOptions = Pick<
  UseQueryOptions<AgentSessionWorkspaceResponse>,
  "enabled" | "refetchInterval"
>;

/**
 * The one query key and fetch for a session page's header. Prefetchers and
 * the page both build from this, so a prefetch lands in the entry the page
 * reads. Its transcript is a separate entry (shared/transcript/sync.ts).
 */
export function agentSessionWorkspaceQueryOptions(sessionId: string | null) {
  return {
    queryKey: ["agent-session-workspace", sessionId] as const,
    queryFn: ({ signal }: { signal?: AbortSignal }) => fetchAgentSessionWorkspace(sessionId!, { signal }),
    staleTime: 10_000,
    gcTime: 5 * 60_000,
  };
}

export function useAgentSessionWorkspace(sessionId: string | null, options: AgentSessionWorkspaceQueryOptions = {}) {
  return useQuery<AgentSessionWorkspaceResponse>({
    ...agentSessionWorkspaceQueryOptions(sessionId),
    enabled: options.enabled ?? !!sessionId,
    refetchInterval: options.refetchInterval,
  });
}

/**
 * Hook to fetch distinct filters for sessions.
 */
export function useAgentSessionFilters(daysBack: number | null = null, enabled: boolean = true, includeHidden: boolean = false) {
  return useQuery<AgentFiltersResponse>({
    queryKey: ["agent-session-filters", daysBack, includeHidden],
    queryFn: () => fetchAgentFilters(daysBack, includeHidden),
    enabled,
    staleTime: 5 * 60_000,
    gcTime: 10 * 60_000,
  });
}

/**
 * Hook to fetch distinct filter values (alias for timeline usage).
 */
export function useAgentFilters(daysBack: number | null = null, enabled: boolean = true, includeHidden: boolean = false) {
  return useAgentSessionFilters(daysBack, enabled, includeHidden);
}

/**
 * Hook for recall (turn-level semantic search with context).
 */
export function useRecall(
  filters: RecallFilters,
  options: { enabled?: boolean } = {}
) {
  return useQuery<RecallResponse>({
    queryKey: ["recall", filters],
    queryFn: () => fetchRecall(filters),
    enabled: options.enabled !== false && !!filters.query,
    staleTime: 60_000,
    gcTime: 5 * 60_000,
  });
}

/** Fetch one bounded recall expansion only after the user opens its card. */
export function useRecallContext(ref: string | null) {
  return useQuery<RecallContextResponse>({
    queryKey: ["recall-context", ref],
    queryFn: () => fetchRecallContext(ref!),
    enabled: !!ref,
    staleTime: 5 * 60_000,
    gcTime: 10 * 60_000,
  });
}
