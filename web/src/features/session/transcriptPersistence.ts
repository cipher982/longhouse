/**
 * Wires the React Query cache to on-device transcript history
 * (`shared/api/transcriptCache.ts`, session-view-terminal-parity C5).
 *
 * - Writes: the session page's first workspace page, its paged transcript
 *   (newest PAGES_PER_SESSION pages) and any full tool bodies loaded, a moment
 *   after each lands from the network.
 * - Paint: when the session page (or the rail warming it) asks for a session
 *   the cache doesn't hold, the disk copy is seeded marked stale, so the
 *   page's own fetch still runs and replaces it. Disk beats a skeleton; the
 *   network beats disk.
 * - Older pages: once the session is open and its tail came from the network,
 *   the stored pages above it are stitched on with the same rules the live
 *   tail refresh uses (`stitchProjectionTail`), so scrolling up reads disk
 *   before the network. Another head session drops them (a rebuild keeps row ids).
 */
import type { InfiniteData, Query, QueryClient, QueryKey } from "@tanstack/react-query";
import {
  agentSessionWorkspaceQueryOptions,
  noteOlderPagesRestored,
  stitchProjectionTail,
} from "@/shared/api/useAgentSessions";
import type {
  AgentSessionProjectionResponse,
  AgentSessionWorkspaceResponse,
  SessionEventBodiesResponse,
  TimelineSessionsListResponse,
} from "@/shared/api/agents";
import {
  BODIES_PER_SESSION,
  PAGES_PER_SESSION,
  forgetCachedSession,
  MAX_CACHED_LIST_ROWS,
  listCachedSessions,
  readCachedList,
  readCachedTranscript,
  writeCachedList,
  writeCachedTranscript,
} from "@/shared/api/transcriptCache";

/** The page size the session page and the rail both use (one cache entry). */
const PAGE_SIZE = 200;
/** How many sessions the startup paint seeds: the ones a ⌃-number reaches. */
export const STARTUP_PAINT_COUNT = 8;
const WRITE_DELAY_MS = 1_000;

type ProjectionPages = InfiniteData<AgentSessionProjectionResponse>;
type WorkspaceRecord = { workspace: AgentSessionWorkspaceResponse; savedAt: number };
type PagesRecord = { pages: ProjectionPages["pages"]; pageParams: ProjectionPages["pageParams"]; savedAt: number };
type BodiesRecord = { entries: { cursors: string[]; response: SessionEventBodiesResponse }[] };

const workspaceKey = (sessionId: string) =>
  agentSessionWorkspaceQueryOptions(sessionId, { limit: PAGE_SIZE }).queryKey;
const pagesKey = (sessionId: string) =>
  ["agent-session-projection-infinite", sessionId, { limit: PAGE_SIZE, branch_mode: "head" }] as const;

type Params = Record<string, unknown> | undefined;

/** Only the owner's own head-branch view at the shared page size is kept. */
function persistedKind(queryKey: readonly unknown[]): "workspace" | "pages" | "bodies" | null {
  const params = queryKey[2] as Params;
  if (typeof queryKey[1] !== "string") return null;
  if (queryKey[0] === "agent-session-workspace") {
    return params?.limit === PAGE_SIZE && params?.branch_mode === "head" ? "workspace" : null;
  }
  if (queryKey[0] === "agent-session-projection-infinite") {
    return params?.limit === PAGE_SIZE && params?.branch_mode === "head" ? "pages" : null;
  }
  if (queryKey[0] === "agent-session-event-bodies") return Array.isArray(queryKey[2]) ? "bodies" : null;
  return null;
}

/** Rows keep their ids across render generations, so only another head session is another transcript. */
function sameTranscript(left: AgentSessionProjectionResponse, right: AgentSessionProjectionResponse): boolean {
  return left.head_session_id === right.head_session_id;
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
  const olderPagesDone = new Set<string>();
  const olderPagesRunning = new Set<string>();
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

  const writePages = (sessionId: string) =>
    scheduleWrite(`pages:${sessionId}`, async () => {
      const key = pagesKey(sessionId);
      const data = queryClient.getQueryData<ProjectionPages>(key);
      if (!data || fromDisk(key) || data.pages.length < 2) return;
      await writeCachedTranscript(sessionId, "pages", {
        pages: data.pages.slice(-PAGES_PER_SESSION),
        pageParams: data.pageParams.slice(-PAGES_PER_SESSION),
        savedAt: Date.now(),
      } satisfies PagesRecord);
    });

  const writeBodies = (sessionId: string, cursors: string[], response: SessionEventBodiesResponse) =>
    scheduleWrite(`bodies:${sessionId}:${cursors.join(",")}`, async () => {
      if (!response.events.length) return;
      const stored = (await readCachedTranscript<BodiesRecord>(sessionId, "bodies"))?.entries ?? [];
      const id = cursors.join(",");
      const entries = [...stored.filter((entry) => entry.cursors.join(",") !== id), { cursors, response }];
      await writeCachedTranscript(sessionId, "bodies", { entries: entries.slice(-BODIES_PER_SESSION) } satisfies BodiesRecord);
    });

  /** Seed a session's workspace (and its tail page) from disk, unless the network got there first. */
  const paintFromDisk = async (sessionId: string): Promise<void> => {
    if (queryClient.getQueryData(workspaceKey(sessionId)) !== undefined) return;
    const record = await readCachedTranscript<WorkspaceRecord>(sessionId, "workspace");
    if (!record?.workspace || queryClient.getQueryData(workspaceKey(sessionId)) !== undefined) return;
    // A disk copy vouches for no revision: without one the page treats its
    // transcript as unknown and reads it as soon as the server reports where
    // the transcript is (transcript-revision-sync.md). `updatedAt` from disk
    // keeps the workspace stale, so the mounted page refetches it too.
    const tail = record.workspace.projection
      ? { ...record.workspace.projection, transcript_revision: undefined }
      : record.workspace.projection;
    seed(workspaceKey(sessionId), { ...record.workspace, projection: tail }, record.savedAt);
    if (tail && queryClient.getQueryData(pagesKey(sessionId)) === undefined) {
      seed(pagesKey(sessionId), { pages: [tail], pageParams: [{ anchor: "tail" }] } satisfies ProjectionPages, record.savedAt);
    }
  };

  /** A single network-fresh tail page: the only state older pages are stitched onto. */
  const freshSingleTail = (sessionId: string): ProjectionPages | null => {
    const key = pagesKey(sessionId);
    const current = queryClient.getQueryData<ProjectionPages>(key);
    return current && current.pages.length === 1 && !fromDisk(key) ? current : null;
  };

  /** Stitch stored older pages above a network-fresh tail, and restore opened tool bodies. */
  const restoreOlderPages = async (sessionId: string): Promise<void> => {
    olderPagesRunning.add(sessionId);
    try {
      const [bodies, record] = await Promise.all([
        readCachedTranscript<BodiesRecord>(sessionId, "bodies"),
        readCachedTranscript<PagesRecord>(sessionId, "pages"),
      ]);
      for (const entry of bodies?.entries ?? []) {
        const key = ["agent-session-event-bodies", sessionId, entry.cursors] as const;
        if (queryClient.getQueryData(key) === undefined) queryClient.setQueryData(key, entry.response);
      }
      const current = freshSingleTail(sessionId);
      // Not ready (a refetch replaced the tail meanwhile): the next update retries.
      if (!current) return;
      olderPagesDone.add(sessionId);
      if (!record?.pages.length) return;
      const tail = current.pages[0];
      const storedTail = record.pages[record.pages.length - 1];
      if (!sameTranscript(storedTail, tail)) {
        // Another head session: those pages describe history this session no
        // longer has.
        await forgetCachedSession(sessionId);
        return;
      }
      const merged = stitchProjectionTail({ pages: record.pages, pageParams: record.pageParams }, tail);
      if (!merged || merged.pages.length < 2) return;
      let restored = false;
      queryClient.setQueryData<ProjectionPages>(pagesKey(sessionId), (latest) => {
        if (latest !== current) return latest;
        restored = true;
        return merged;
      });
      // Their input rows are as old as the disk copy: the open page reads
      // any that may have moved since.
      if (restored) noteOlderPagesRestored(sessionId);
    } finally {
      olderPagesRunning.delete(sessionId);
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
      if (eventType === "added" && data === undefined) void paintFromDisk(sessionId);
      if (data && query.state.status === "success" && !fromDisk(query.queryKey)) writeWorkspace(sessionId);
      return;
    }
    if (kind === "bodies") {
      if (data && query.state.status === "success") {
        writeBodies(sessionId, query.queryKey[2] as string[], data as SessionEventBodiesResponse);
      }
      return;
    }
    // pages
    if (!data || fromDisk(query.queryKey)) return;
    if (
      !olderPagesDone.has(sessionId) &&
      !olderPagesRunning.has(sessionId) &&
      query.state.fetchStatus === "idle" &&
      // An open page, not a background follower's pin (enabled: false): only
      // a page the reader scrolls needs the older pages back.
      query.observers.some((observer) => observer.options.enabled !== false) &&
      freshSingleTail(sessionId)
    ) {
      void restoreOlderPages(sessionId);
    }
    writePages(sessionId);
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
        .findAll({ queryKey: ["agent-session-workspace"] })
        .filter((query) => persistedKind(query.queryKey) === "workspace" && query.state.data === undefined)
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
