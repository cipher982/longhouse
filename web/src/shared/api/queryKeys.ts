/**
 * Every TanStack Query key starts with one of these roots.
 *
 * The `Register` augmentation below makes this a compile-time rule: a query
 * key, mutation key or filter (`invalidateQueries`, `setQueryData`, ...) whose
 * first element is not listed here fails `tsc`. That closes the class of bug
 * where an invalidation names a key nothing reads, which fails silently.
 *
 * `queryKeys.test.ts` checks the other direction: every root here must have a
 * reader (`useQuery`, `useInfiniteQuery`, `useSuspenseQuery`, `queryOptions`,
 * `infiniteQueryOptions` or a prefetch/fetch/ensure call) somewhere in
 * `web/src`, so a root nobody reads also fails.
 *
 * To add a root: add the string to `QUERY_KEY_ROOTS` (keep the list sorted)
 * and use it from the hook or `queryOptions` that reads it.
 */
export const QUERY_KEY_ROOTS = [
  "agent-session-event-bodies",
  "agent-session-filters",
  "agent-session-preview",
  "agent-session-projection-infinite",
  "agent-session-summaries",
  "agent-session-turn-index",
  "agent-session-workspace",
  "agent-sessions",
  "auth-methods",
  "client-render-beacons",
  "current-user",
  "device-tokens",
  "import-status",
  "launch-workspaces",
  "machine-directory",
  "machine-models",
  "machine-summaries",
  "recall",
  "recall-context",
  "session-continuation-targets",
  "session-input",
  "session-inputs",
  "session-lock",
  "session-subagents",
  "speed",
  "user-data",
] as const;

export type QueryKeyRoot = (typeof QUERY_KEY_ROOTS)[number];

declare module "@tanstack/react-query" {
  interface Register {
    queryKey: readonly [QueryKeyRoot, ...ReadonlyArray<unknown>];
    mutationKey: readonly [QueryKeyRoot, ...ReadonlyArray<unknown>];
  }
}
