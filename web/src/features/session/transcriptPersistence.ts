/**
 * Wires the React Query cache to on-device transcript history
 * (`shared/api/transcriptCache.ts`).
 *
 * - Writes: the session page's header, the newest rows of its transcript
 *   window and any full tool bodies loaded, a moment after each lands from
 *   the network.
 * - Paint: when the session page (or the rail warming it) asks for a session
 *   the cache doesn't hold, the disk copy is seeded, marked as one. The page
 *   shows it at once and asks the server for the window as it is now, naming
 *   the rows it painted. Disk beats a skeleton; the network beats disk.
 */
import type { Query, QueryClient, QueryKey } from "@tanstack/react-query";
import { agentSessionWorkspaceQueryOptions } from "@/shared/api/useAgentSessions";
import type {
  AgentSessionWorkspaceResponse,
  SessionEventBodiesResponse,
  TimelineSessionsListResponse,
} from "@/shared/api/agents";
import {
  BODIES_PER_SESSION,
  MAX_CACHED_LIST_ROWS,
  ROWS_PER_SESSION,
  listCachedSessions,
  readCachedList,
  readCachedTranscript,
  writeCachedList,
  writeCachedTranscript,
} from "@/shared/api/transcriptCache";
import { heldTranscript, holdTranscript } from "@/shared/transcript/sync";
import { newestRows, type TranscriptWindow } from "@/shared/transcript/window";

/** How many sessions the startup paint seeds: the ones a ⌃-number reaches. */
export const STARTUP_PAINT_COUNT = 8;
const WRITE_DELAY_MS = 1_000;

type WorkspaceRecord = { workspace: AgentSessionWorkspaceResponse; savedAt: number };
type BodiesRecord = { entries: { cursors: string[]; response: SessionEventBodiesResponse }[] };

const workspaceKey = (sessionId: string) => agentSessionWorkspaceQueryOptions(sessionId).queryKey;

/** Only the head-branch view is kept. */
function persistedKind(queryKey: readonly unknown[]): "workspace" | "transcript" | "bodies" | null {
  if (typeof queryKey[1] !== "string") return null;
  if (queryKey[0] === "agent-session-workspace") return "workspace";
  if (queryKey[0] === "session-transcript") return queryKey[2] === "head" ? "transcript" : null;
  if (queryKey[0] === "agent-session-event-bodies") return Array.isArray(queryKey[2]) ? "bodies" : null;
  return null;
}

export type TranscriptPersistence = {
  /** Startup: seed the most recently used sessions so the rail and ⌘K paint from disk. */
  paintRecentSessions: () => Promise<void>;
  stop: () => void;
};

export function startTranscriptPersistence(
  queryClient: QueryClient,
  { writeDelayMs = WRITE_DELAY_MS }: { writeDelayMs?: number } = {},
): TranscriptPersistence {
  /**
   * The `dataUpdatedAt` of each entry this module seeded from disk. An entry
   * still carrying it holds the disk copy: never written back, never trusted
   * as fresh. A network answer always moves `dataUpdatedAt`, even when
   * structural sharing hands back the very object seeded (an unchanged
   * session), so identity can't tell the two apart; the timestamp can.
   */
  const seededAt = new Map<string, number>();
  const fromDisk = (queryKey: QueryKey): boolean => {
    const query = queryClient.getQueryCache().find({ queryKey, exact: true });
    return Boolean(query && seededAt.get(query.queryHash) === query.state.dataUpdatedAt);
  };
  const seed = (queryKey: QueryKey, data: unknown, updatedAt: number) => {
    queryClient.setQueryData(queryKey, data, { updatedAt });
    const query = queryClient.getQueryCache().find({ queryKey, exact: true });
    if (query) seededAt.set(query.queryHash, query.state.dataUpdatedAt);
  };
  const bodiesRestored = new Set<string>();
  const pendingWrites = new Map<string, number>();

  const scheduleWrite = (key: string, write: () => Promise<void>) => {
    const existing = pendingWrites.get(key);
    if (existing !== undefined) window.clearTimeout(existing);
    pendingWrites.set(
      key,
      window.setTimeout(() => {
        pendingWrites.delete(key);
        void write();
      }, writeDelayMs),
    );
  };

  const writeWorkspace = (sessionId: string) =>
    scheduleWrite(`workspace:${sessionId}`, async () => {
      const key = workspaceKey(sessionId);
      const workspace = queryClient.getQueryData<AgentSessionWorkspaceResponse>(key);
      if (!workspace || fromDisk(key)) return;
      await writeCachedTranscript(sessionId, "workspace", { workspace, savedAt: Date.now() } satisfies WorkspaceRecord);
    });

  const writeRows = (sessionId: string) =>
    scheduleWrite(`transcript:${sessionId}`, async () => {
      const window = heldTranscript(queryClient, sessionId);
      if (!window || window.saved) return;
      await writeCachedTranscript(sessionId, "transcript", newestRows(window, ROWS_PER_SESSION));
    });

  const writeBodies = (sessionId: string, cursors: string[], response: SessionEventBodiesResponse) =>
    scheduleWrite(`bodies:${sessionId}:${cursors.join(",")}`, async () => {
      if (!response.events.length) return;
      const stored = (await readCachedTranscript<BodiesRecord>(sessionId, "bodies"))?.entries ?? [];
      const id = cursors.join(",");
      const entries = [...stored.filter((entry) => entry.cursors.join(",") !== id), { cursors, response }];
      await writeCachedTranscript(sessionId, "bodies", { entries: entries.slice(-BODIES_PER_SESSION) } satisfies BodiesRecord);
    });

  /** Seed a session's header and rows from disk, unless the network got there first. */
  const paintFromDisk = async (sessionId: string): Promise<void> => {
    await Promise.all([paintHeader(sessionId), paintRows(sessionId)]);
  };

  const paintHeader = async (sessionId: string): Promise<void> => {
    if (queryClient.getQueryData(workspaceKey(sessionId)) !== undefined) return;
    const record = await readCachedTranscript<WorkspaceRecord>(sessionId, "workspace");
    if (!record?.workspace || queryClient.getQueryData(workspaceKey(sessionId)) !== undefined) return;
    // `updatedAt` from disk keeps it stale, so the mounted page reads it too.
    seed(workspaceKey(sessionId), record.workspace, record.savedAt);
  };

  const paintRows = async (sessionId: string): Promise<void> => {
    if (heldTranscript(queryClient, sessionId)) return;
    const window = await readCachedTranscript<TranscriptWindow>(sessionId, "transcript");
    if (!window || heldTranscript(queryClient, sessionId)) return;
    holdTranscript(queryClient, sessionId, "head", { ...window, expanded: false, saved: true });
  };

  /** Tool bodies opened before, for an open page. */
  const restoreBodies = async (sessionId: string): Promise<void> => {
    if (bodiesRestored.has(sessionId)) return;
    bodiesRestored.add(sessionId);
    const bodies = await readCachedTranscript<BodiesRecord>(sessionId, "bodies");
    for (const entry of bodies?.entries ?? []) {
      const key = ["agent-session-event-bodies", sessionId, entry.cursors] as const;
      if (queryClient.getQueryData(key) === undefined) queryClient.setQueryData(key, entry.response);
    }
  };

  /** Plain browse views only; a search is a question, not a last list. */
  const listViewKey = (queryKey: readonly unknown[]): string | null => {
    if (queryKey[0] !== "agent-sessions") return null;
    const filters = queryKey[1] as Record<string, unknown> | undefined;
    if (!filters || filters.query || filters.mode) return null;
    return JSON.stringify(filters);
  };

  const paintListFromDisk = async (queryKey: QueryKey, viewKey: string): Promise<void> => {
    const record = await readCachedList<TimelineSessionsListResponse>(viewKey);
    if (!record?.value || queryClient.getQueryData(queryKey) !== undefined) return;
    // Never fresh, however recently it was saved: the page's own read must run,
    // since this list is what the user last saw, not what Longhouse says now.
    seed(queryKey, record.value, 0);
  };

  const onQuery = (query: Query, eventType: "added" | "updated") => {
    const viewKey = listViewKey(query.queryKey);
    if (viewKey) {
      const data = query.state.data as TimelineSessionsListResponse | undefined;
      if (eventType === "added" && data === undefined) void paintListFromDisk(query.queryKey, viewKey);
      if (data && query.state.status === "success" && !fromDisk(query.queryKey)) {
        scheduleWrite(`list:${viewKey}`, async () => {
          const latest = queryClient.getQueryData<TimelineSessionsListResponse>(query.queryKey);
          if (!latest || fromDisk(query.queryKey)) return;
          await writeCachedList(viewKey, { ...latest, sessions: latest.sessions.slice(0, MAX_CACHED_LIST_ROWS) });
        });
      }
      return;
    }
    const kind = persistedKind(query.queryKey);
    if (!kind) return;
    const sessionId = query.queryKey[1] as string;
    const data = query.state.data as object | undefined;

    if (kind === "workspace") {
      if (eventType === "added" && data === undefined) void paintHeader(sessionId);
      if (data && query.state.status === "success" && !fromDisk(query.queryKey)) writeWorkspace(sessionId);
      return;
    }
    if (kind === "bodies") {
      if (data && query.state.status === "success") {
        writeBodies(sessionId, query.queryKey[2] as string[], data as SessionEventBodiesResponse);
      }
      return;
    }
    if (eventType === "added" && data === undefined) void paintRows(sessionId);
    // An open page, not a background follower's pin (enabled: false).
    if (query.observers.some((observer) => observer.options.enabled !== false)) void restoreBodies(sessionId);
    if (data) writeRows(sessionId);
  };

  const unsubscribe = queryClient.getQueryCache().subscribe((event) => {
    if (event.type === "added") onQuery(event.query, "added");
    else if (event.type === "updated" || event.type === "observerAdded") onQuery(event.query, "updated");
  });
  return {
    paintRecentSessions: async () => {
      // Sessions already asked for while the user was still loading, then the
      // most recently used ones.
      const waiting = queryClient
        .getQueryCache()
        .findAll()
        .filter((query) => ["workspace", "transcript"].includes(persistedKind(query.queryKey) ?? "") && query.state.data === undefined)
        .map((query) => query.queryKey[1] as string);
      await Promise.all(
        queryClient
          .getQueryCache()
          .findAll({ queryKey: ["agent-sessions"] })
          .filter((query) => query.state.data === undefined)
          .map((query) => {
            const viewKey = listViewKey(query.queryKey);
            return viewKey ? paintListFromDisk(query.queryKey, viewKey) : undefined;
          }),
      );
      const recent = (await listCachedSessions()).slice(0, STARTUP_PAINT_COUNT);
      await Promise.all(Array.from(new Set([...waiting, ...recent])).map((sessionId) => paintFromDisk(sessionId)));
    },
    stop: () => {
      unsubscribe();
      for (const timer of pendingWrites.values()) window.clearTimeout(timer);
      pendingWrites.clear();
    },
  };
}
