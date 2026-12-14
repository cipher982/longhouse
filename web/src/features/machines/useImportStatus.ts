import { useQuery } from "@tanstack/react-query";
import { getImportStatus } from "@/shared/api/index";

export const IMPORT_STATUS_QUERY_KEY = ["import-status"] as const;

/** While a machine is importing, its counters move with every heartbeat. */
export const IMPORT_ACTIVE_POLL_MS = 15_000;
/** Nothing importing: only a newly connected machine can change that. */
export const IMPORT_IDLE_POLL_MS = 120_000;

/**
 * Progress of every machine's history import. Import progress is not pushed,
 * so this polls: fast while something is importing, slow otherwise. TanStack
 * pauses intervals while the tab is hidden.
 */
export function useImportStatus({ enabled = true } = {}) {
  return useQuery({
    queryKey: IMPORT_STATUS_QUERY_KEY,
    queryFn: getImportStatus,
    enabled,
    refetchInterval: (query) => (query.state.data?.active ? IMPORT_ACTIVE_POLL_MS : IMPORT_IDLE_POLL_MS),
    staleTime: 10_000,
    retry: false,
  });
}
