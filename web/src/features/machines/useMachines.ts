import { useEffect } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  connectMachineDirectoryStream,
  listMachineSummaries,
  listMachines,
  type MachineDirectoryResponse,
} from "@/shared/api/index";

export const MACHINE_DIRECTORY_QUERY_KEY = ["machine-directory"] as const;
export const MACHINE_SUMMARIES_QUERY_KEY = ["machine-summaries"] as const;

/**
 * Backstop for a stream that died without closing. Online/offline and
 * readiness are pushed (useMachineDirectoryStream), so nothing here needs a
 * poll to be current; TanStack pauses intervals while the tab is hidden.
 */
export const MACHINE_RECONCILIATION_MS = 120_000;

/**
 * Directory alone: the nav status, the launch sheet and the session readout
 * share this cache entry, which the machine stream writes into.
 */
export function useMachineDirectory({ enabled = true, refetchInterval = false }: { enabled?: boolean; refetchInterval?: number | false } = {}) {
  return useQuery({
    queryKey: MACHINE_DIRECTORY_QUERY_KEY,
    queryFn: listMachines,
    enabled,
    refetchInterval,
    staleTime: 15_000,
    retry: false,
  });
}

/** Share directory facts while summaries load or fail; the stream keeps them current. */
export function useMachineDirectoryForSummary({ hasData }: { hasData: boolean }) {
  return useMachineDirectory({ enabled: !hasData });
}

/**
 * Directory + activity + sync for the Machines page and a machine's page.
 * A directory change pushed by the stream invalidates this, so a machine
 * going on or offline shows at once. Activity and sync are not pushed; they
 * refresh on that invalidation, on focus, and on the slow reconciliation.
 */
export function useMachineSummaries() {
  return useQuery({
    queryKey: MACHINE_SUMMARIES_QUERY_KEY,
    queryFn: () => listMachineSummaries(14),
    refetchInterval: MACHINE_RECONCILIATION_MS,
    // One quick retry, then say so: a spinner that outlasts an outage reads as a hang.
    retry: 1,
    staleTime: 10_000,
  });
}

// last_seen_at moves with every heartbeat, so a REST read and the stream's
// snapshot always differ there. Like the server, it is not a change.
function directorySignature(directory: MachineDirectoryResponse): string {
  return JSON.stringify((directory.machines ?? []).map(({ last_seen_at: _lastSeenAt, ...machine }) => machine));
}

function sameDirectory(a: MachineDirectoryResponse | undefined, b: MachineDirectoryResponse): boolean {
  return a !== undefined && directorySignature(a) === directorySignature(b);
}

/**
 * The one machine-directory subscription, mounted app-wide by the nav status.
 * Every pushed directory replaces the shared cache entry (no refetch) and,
 * when it differs, invalidates the summaries the Machines pages read.
 *
 * It closes while the tab is hidden: every connect starts with a full
 * snapshot, so returning to the tab is itself the refresh.
 */
export function useMachineDirectoryStream({ enabled = true }: { enabled?: boolean } = {}) {
  const queryClient = useQueryClient();

  useEffect(() => {
    if (!enabled || typeof EventSource === "undefined") return;
    return connectMachineDirectoryStream((directory) => {
      const previous = queryClient.getQueryData<MachineDirectoryResponse>(MACHINE_DIRECTORY_QUERY_KEY);
      queryClient.setQueryData(MACHINE_DIRECTORY_QUERY_KEY, directory);
      if (!sameDirectory(previous, directory)) {
        void queryClient.invalidateQueries({ queryKey: MACHINE_SUMMARIES_QUERY_KEY });
      }
    });
  }, [enabled, queryClient]);
}
