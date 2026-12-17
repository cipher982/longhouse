/**
 * React Query hooks for Longhouse agent session data.
 *
 * Used by the Session Picker modal and other session UIs.
 */

import {
  infiniteQueryOptions,
  useInfiniteQuery,
  useQuery,
  useQueryClient,
  keepPreviousData,
  type InfiniteData,
  type QueryClient,
  type QueryKey,
  type UseQueryOptions,
} from "@tanstack/react-query";
import {
  fetchAgentSessions,
  nudgeEventStreams,
  fetchAgentSessionProjection,
  fetchAgentSessionWorkspace,
  fetchAgentFilters,
  fetchRecall,
  fetchRecallContext,
  type AgentSessionFilters,
  type TimelineSessionsListResponse,
  type AgentSessionProjectionResponse,
  type AgentSessionWorkspaceResponse,
  type AgentFiltersResponse,
  type RecallFilters,
  type RecallResponse,
  type RecallContextResponse,
} from "./index";
import { ApiError } from "./base";
import { retryDelayAcrossRestart, shouldRetryAcrossRestart } from "./catalogRetry";
import {
  hasOlderInputs,
  inputItemIdentity,
  inputSignature,
  inputsSeqOf,
  inputMayMove,
  isInputItem,
  settleInputItems,
} from "./projectionInputs";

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

type AgentSessionWorkspaceParams = {
  limit?: number;
  branch_mode?: "head" | "all";
};

/**
 * The one query key and fetch for a session workspace. Prefetchers and the
 * session page both build from this, so a prefetch lands in the cache entry
 * the page reads.
 *
 * With `headerRefreshFrom`, a refresh of a workspace whose transcript pages
 * are already held reads only the header (`include_projection=false`) and
 * keeps the held tail page as its projection: the transcript itself moves
 * only through the revision-driven page reads (catalog-read-path.md). The
 * first read, and any read with no pages held, is a full one.
 */
export function agentSessionWorkspaceQueryOptions(
  sessionId: string | null,
  { limit = 200, branch_mode = "head" }: AgentSessionWorkspaceParams = {},
  headerRefreshFrom?: QueryClient,
) {
  const params = { limit, branch_mode };
  const queryKey = ["agent-session-workspace", sessionId, params] as const;
  return {
    queryKey,
    queryFn: async ({ signal }: { signal?: AbortSignal }) => {
      const heldTail = () =>
        headerRefreshFrom && headerRefreshFrom.getQueryData(queryKey) !== undefined
          ? tailPage(
              headerRefreshFrom.getQueryData<InfiniteData<AgentSessionProjectionResponse>>([
                "agent-session-projection-infinite",
                sessionId,
                params,
              ]),
            )
          : undefined;
      const held = heldTail();
      if (held) {
        const header = await fetchAgentSessionWorkspace(sessionId!, {
          ...params,
          include_projection: false,
          signal,
        });
        // Read the tail again: a transcript read may have landed meanwhile.
        return { ...header, projection: heldTail() ?? held };
      }
      const workspace = await fetchAgentSessionWorkspace(sessionId!, { ...params, signal });
      // Its projection seeds the transcript pages: a full tail read.
      if (workspace.projection) tailReadFromNetworkAt.set(workspace.projection, Date.now());
      return workspace;
    },
    staleTime: 10_000,
    gcTime: 5 * 60_000,
  };
}

export function useAgentSessionWorkspace(
  sessionId: string | null,
  options: AgentSessionWorkspaceQueryOptions &
    AgentSessionWorkspaceParams & {
      /** Refresh only the header once the session's transcript pages are held. */
      headerRefresh?: boolean;
    } = {},
) {
  const { enabled, refetchInterval, headerRefresh = false, ...params } = options;
  const queryClient = useQueryClient();

  return useQuery<AgentSessionWorkspaceResponse>({
    ...agentSessionWorkspaceQueryOptions(sessionId, params, headerRefresh ? queryClient : undefined),
    enabled: enabled ?? !!sessionId,
    refetchInterval,
  });
}

type ProjectionPageParam =
  /**
   * `retained`: rows that slid out of the tail window while the page was
   * open, kept so nothing the reader saw vanishes. At most one such page, just
   * above the tail.
   */
  | {
      anchor: "tail";
      cursor?: string;
      retained?: true;
      /** The id of the row `cursor` names: a rebuild that moved it is read past by id (renewCursor). */
      row?: AgentEventId;
      /** Rows to read for an older page, when not the query's own limit (denseOlderLimit). */
      limit?: number;
    }
  | { anchor: "start"; offset: number; limit: number };

type AgentEventId = NonNullable<AgentSessionProjectionResponse["items"][number]["event"]>["id"];

/** The server's most rows per projection read. */
const MAX_PROJECTION_LIMIT = 1000;

/**
 * How many rows to read above `page`. Tool calls and their results fold into
 * a few short work rows, so a page that is mostly tool rows adds little height
 * and a reader scrolling up would outrun page after page of it. Read five
 * times as many rows above such a page: on dogfood (2026-12-14) 1,000 rows
 * took 263-486 ms against 113-152 ms for 200.
 */
export function denseOlderLimit(page: AgentSessionProjectionResponse, limit: number): number | undefined {
  if (page.items.length === 0) return undefined;
  let toolRows = 0;
  for (const item of page.items) {
    if (item.event && (item.event.tool_name || item.event.role === "tool")) toolRows += 1;
  }
  return toolRows / page.items.length >= 0.6 ? Math.min(MAX_PROJECTION_LIMIT, limit * 5) : undefined;
}

/**
 * The current cursor of a row a rebuild moved, so the host refused the held
 * one (409 stale_generation): reads back from the newest rows until the row,
 * by id, which is permanent. Null when it is not within a round's reads.
 */
async function renewCursor(
  sessionId: string,
  branch_mode: "head" | "all",
  row: AgentEventId,
  signal?: AbortSignal,
): Promise<string | null> {
  let cursor: string | undefined;
  for (let read = 0; read < MAX_JOIN_READS; read += 1) {
    const page = await fetchAgentSessionProjection(sessionId, { limit: JOIN_READ_ROWS, anchor: "tail", cursor, branch_mode, signal });
    const found = page.items.find((item) => item.event?.id === row)?.event?.cursor;
    if (found) return found;
    if (!page.has_more || !page.next_cursor) return null;
    cursor = page.next_cursor;
  }
  return null;
}

/**
 * The transcript pages of a session: the one cache entry the session page
 * renders from, and the one a background follower keeps current
 * (rail/sessionFollower.ts). Both must build it here so they share the key
 * and the page logic.
 */
export function agentSessionProjectionPagesOptions(
  sessionId: string | null,
  options: {
    limit?: number;
    enabled?: boolean;
    branch_mode?: "head" | "all";
    initialPage?: AgentSessionProjectionResponse | null;
  } = {},
) {
  const { limit = 1000, enabled = true, branch_mode = "head", initialPage = null } = options;
  return infiniteQueryOptions<
    AgentSessionProjectionResponse,
    Error,
    InfiniteData<AgentSessionProjectionResponse>,
    QueryKey,
    ProjectionPageParam
  >({
    queryKey: ["agent-session-projection-infinite", sessionId, { limit, branch_mode }],
    queryFn: async ({ pageParam, signal }) => {
      const read = (cursor: string | undefined) =>
        fetchAgentSessionProjection(sessionId!, {
          limit: pageParam.anchor === "tail" ? (pageParam.limit ?? limit) : pageParam.limit,
          anchor: pageParam.anchor,
          cursor,
          offset: pageParam.anchor === "start" ? pageParam.offset : undefined,
          branch_mode,
          signal,
        });
      let page: AgentSessionProjectionResponse;
      try {
        page = await read(pageParam.anchor === "tail" ? pageParam.cursor : undefined);
      } catch (error) {
        // An older page whose cursor's row a rebuild moved: page on from where
        // that row stands now.
        if (pageParam.anchor !== "tail" || pageParam.row == null || !isStaleCursor(error)) throw error;
        const renewed = await renewCursor(sessionId!, branch_mode, pageParam.row, signal);
        if (!renewed) throw error;
        page = await read(renewed);
      }
      // Reading the newest page is a full tail read: deltas may build on it.
      if (pageParam.anchor === "tail" && !pageParam.cursor) lastFullTailRefreshAt.set(sessionId!, Date.now());
      return page;
    },
    initialPageParam: { anchor: "tail" },
    // The initial page is the latest tail window. "Previous" pages are older
    // slices prepended above it in display order.
    getPreviousPageParam: (firstPage) => {
      if (firstPage.generation_id) {
        const cursor = firstPage.next_cursor;
        if (!firstPage.has_more || !cursor) return undefined;
        const row = firstPage.items.find((item) => item.event?.cursor === cursor)?.event?.id;
        const olderLimit = denseOlderLimit(firstPage, limit);
        return { anchor: "tail", cursor, ...(row != null ? { row } : {}), ...(olderLimit ? { limit: olderLimit } : {}) };
      }
      const currentOffset = firstPage.page_offset ?? 0;
      if (currentOffset <= 0) return undefined;

      const previousLimit = Math.min(limit, currentOffset);
      return {
        anchor: "start",
        offset: currentOffset - previousLimit,
        limit: previousLimit,
      };
    },
    getNextPageParam: () => undefined,
    enabled: !!sessionId && enabled,
    // Keep the seed page anchored to the tail so refetches continue to track
    // newly appended events after the session grows beyond one page.
    initialData: initialPage
      ? { pages: [initialPage], pageParams: [{ anchor: "tail" }] }
      : undefined,
    // The held tail's transcript_revision decides when to read again
    // (transcript-revision-sync.md): useSessionWorkspace compares it with
    // every revision the server reports and calls
    // refreshAgentSessionProjectionTail. There is no built-in refetch: React
    // Query refetches an infinite query from its first page param, which is
    // the oldest page the reader loaded, and stops there, so the page fell
    // back to that one page and dropped the tail. "static" also makes every
    // invalidation skip it, including the whole-cache one after a server
    // restart (Layout), which did exactly that on the dogfood host.
    refetchOnMount: false,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
    staleTime: "static",
    gcTime: 5 * 60_000,
  });
}

export function useAgentSessionProjectionInfinite(
  sessionId: string | null,
  options: Parameters<typeof agentSessionProjectionPagesOptions>[1] = {},
) {
  return useInfiniteQuery(agentSessionProjectionPagesOptions(sessionId, options));
}

type ProjectionInfiniteKey = [
  "agent-session-projection-infinite",
  string,
  { limit: number; branch_mode: "head" | "all" },
];

function projectionItemKey(item: AgentSessionProjectionResponse["items"][number]): string {
  if (item.kind === "event" && item.event) return `event:${item.event.id}`;
  if (item.kind === "action" && item.action) return `action:${item.action.id}`;
  if (item.kind === "input" && item.input) return `input:${inputItemIdentity(item.input)}`;
  return `seam:${item.session_id}:${item.timestamp}`;
}

/**
 * Rows that slid out of the tail window the page keeps while the reader has
 * loaded nothing above them, so a session left open for days stays bounded.
 * Older ones are dropped from the top and stay loadable from there.
 */
export const MAX_RETAINED_ROWS = 400;

type ProjectionPages = InfiniteData<AgentSessionProjectionResponse>;

const isRetainedParam = (param: unknown): boolean =>
  typeof param === "object" && param !== null && (param as { retained?: unknown }).retained === true;

/**
 * The same transcript: rows from one can be joined to rows from the other.
 * A row's id is permanent (transcript-revision-sync.md, "Row identity"), so a
 * rebuild into another render generation is the same transcript: its rows
 * replace the held copies by id, and held cursors keep reading where their
 * rows kept their place. Only another head session is another transcript.
 */
function sameTranscript(
  held: AgentSessionProjectionResponse | undefined,
  fresh: AgentSessionProjectionResponse,
): boolean {
  return held !== undefined && held.head_session_id === fresh.head_session_id;
}

/**
 * Drops the oldest retained rows past MAX_RETAINED_ROWS when the retained page
 * is the top of what the page holds. The cut starts at a row with a cursor, so
 * scrolling up reads the dropped rows back.
 */
function capRetained(data: ProjectionPages): ProjectionPages {
  if (data.pages.length !== 2 || !isRetainedParam(data.pageParams[0])) return data;
  const retained = data.pages[0];
  let from = retained.items.length - MAX_RETAINED_ROWS;
  if (from <= 0) return data;
  while (from < retained.items.length && !retained.items[from].event?.cursor) from += 1;
  const items = retained.items.slice(from);
  if (items.length === 0) return data;
  return {
    pages: [
      {
        ...retained,
        items,
        has_more: true,
        next_cursor: items[0].event?.cursor ?? null,
        page_offset: (retained.page_offset ?? 0) + from,
      },
      data.pages[1],
    ],
    pageParams: data.pageParams,
  };
}

/**
 * Replaces the newest rows of an already-paged transcript with a fresh tail
 * whose first row the held pages already hold, keeping every row above that
 * one: the older pages the reader scrolled up through, and the rows that slid
 * out of the tail window (kept on one retained page above the tail). Rows from
 * the fresh tail replace held copies, so a tool call that finished shows it.
 * Returns null when the fresh tail can't be joined to the held pages (another
 * generation or head session, or no held row matches its first row).
 */
export function stitchProjectionTail(
  data: ProjectionPages,
  freshTail: AgentSessionProjectionResponse,
): ProjectionPages | null {
  if (!sameTranscript(data.pages[data.pages.length - 1], freshTail)) return null;
  // Input rows come and go between reads; the join anchors on a transcript row.
  const firstFresh = freshTail.items.find((item) => !isInputItem(item));
  const firstFreshKey = firstFresh ? projectionItemKey(firstFresh) : null;
  if (!firstFreshKey) return null;
  // The newest held copy of the fresh tail's first row: usually in the old
  // tail, in an older page when the fresh rows reach further back.
  let pageAt = -1;
  let rowAt = -1;
  for (let p = data.pages.length - 1; p >= 0 && pageAt < 0; p -= 1) {
    const at = data.pages[p].items.findIndex((item) => projectionItemKey(item) === firstFreshKey);
    if (at >= 0) {
      pageAt = p;
      rowAt = at;
    }
  }
  if (pageAt < 0) return null;

  const kept = data.pages[pageAt];
  const above = kept.items.slice(0, rowAt);
  const pages = data.pages.slice(0, pageAt);
  const pageParams = data.pageParams.slice(0, pageAt);
  if (above.length > 0) {
    if (pageAt < data.pages.length - 1) {
      // An older page the fresh rows reach into keeps what it held above them.
      pages.push({ ...kept, items: above });
      pageParams.push(data.pageParams[pageAt]);
    } else if (pages.length > 0 && isRetainedParam(pageParams[pageParams.length - 1])) {
      // Rows that slid out join the retained page above the tail.
      const retained = pages[pages.length - 1];
      pages[pages.length - 1] = { ...retained, items: [...retained.items, ...above] };
    } else {
      // The old tail's own cursor and has_more describe the rows above its first row.
      pages.push({ ...kept, items: above });
      pageParams.push({ anchor: "tail", retained: true });
    }
  }
  pages.push(freshTail);
  pageParams.push({ anchor: "tail" });
  return capRetained({ pages, pageParams });
}

function projectionInfiniteQueries(queryClient: QueryClient, sessionId: string) {
  return queryClient
    .getQueryCache()
    .findAll({ queryKey: ["agent-session-projection-infinite", sessionId] });
}

function tailPage(
  data: InfiniteData<AgentSessionProjectionResponse> | undefined,
): AgentSessionProjectionResponse | undefined {
  return data?.pages[data.pages.length - 1];
}

function revisionOf(page: AgentSessionProjectionResponse | undefined): number | null {
  const value = page?.transcript_revision;
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

/**
 * The revision of the transcript this page holds: the lowest held tail
 * revision across the session's projection views, or null when any view has
 * no tail or no revision (then it must read).
 */
export function heldTranscriptRevision(queryClient: QueryClient, sessionId: string): number | null {
  const queries = projectionInfiniteQueries(queryClient, sessionId);
  if (queries.length === 0) return null;
  let held: number | null = Number.POSITIVE_INFINITY;
  for (const query of queries) {
    const revision = revisionOf(tailPage(query.state.data as InfiniteData<AgentSessionProjectionResponse> | undefined));
    if (revision === null) return null;
    held = Math.min(held, revision);
  }
  return held;
}

/**
 * A read that saw an older transcript than the tail already held, or the same
 * transcript with older input rows (a push landed while it read): writing it
 * would move the page backwards, and since a read only happens when the
 * server reports something newer, nothing would move it forward again. The
 * revision only rises, across render generations too (a rebuild raises it).
 */
function isOlderThanHeld(
  held: AgentSessionProjectionResponse | undefined,
  fresh: AgentSessionProjectionResponse,
): boolean {
  const heldRevision = revisionOf(held);
  const freshRevision = revisionOf(fresh);
  return (
    held !== undefined &&
    heldRevision !== null &&
    freshRevision !== null &&
    (freshRevision < heldRevision || (freshRevision === heldRevision && hasOlderInputs(held, fresh)))
  );
}

/**
 * `next`, the tail page replacing `previous`, marked with the `inputs_seq`
 * its inputs must reach (`inputs_owed_seq`) when they are older than ones
 * `previous` showed: a read at a newer transcript revision whose receipts
 * were read before a push the page had applied. Its rows win; its inputs are
 * read again (heldInputsBehind). A page whose inputs reach the mark drops it.
 * The mark lives on the page, not beside it: the query cache copies pages.
 */
function withInputsOwed(
  previous: AgentSessionProjectionResponse,
  next: AgentSessionProjectionResponse,
): AgentSessionProjectionResponse {
  const owed = Math.max(previous.inputs_owed_seq ?? Number.NEGATIVE_INFINITY, inputsSeqOf(previous) ?? Number.NEGATIVE_INFINITY);
  // A page that does not say when it read its inputs proves nothing: the
  // mark stays (the server stamps every read that serves input rows).
  const seq = inputsSeqOf(next);
  const due = Number.isFinite(owed) && (seq === null || seq < owed) ? owed : undefined;
  if (next.inputs_owed_seq === due) return next;
  const marked = { ...next, inputs_owed_seq: due };
  if (due === undefined) delete marked.inputs_owed_seq;
  return marked;
}

/**
 * Whether a held tail took input rows older than ones it showed (a newer
 * transcript read with receipts read before a push): the caller reads again,
 * and that read's inputs are newer.
 */
export function heldInputsBehind(queryClient: QueryClient, sessionId: string): boolean {
  return projectionInfiniteQueries(queryClient, sessionId).some((query) => {
    const tail = tailPage(query.state.data as InfiniteData<AgentSessionProjectionResponse> | undefined);
    return tail?.inputs_owed_seq != null;
  });
}

/** Events re-read before the newest held one, so rows whose state can still change update. */
const DELTA_OVERLAP_EVENTS = 20;
/** A delta never re-reads older rows; one full tail read per this window corrects any drift. */
const FULL_TAIL_REFRESH_MS = 60_000;
const lastFullTailRefreshAt = new Map<string, number>();
/**
 * Tail pages read whole from the server (a workspace read seeds the first
 * one). A page seeded from disk is never here, so it is never mistaken for a
 * fresh full read.
 */
const tailReadFromNetworkAt = new WeakMap<AgentSessionProjectionResponse, number>();

function fullTailReadDue(sessionId: string, tail: AgentSessionProjectionResponse | undefined): boolean {
  let at = lastFullTailRefreshAt.get(sessionId);
  const seeded = tail ? tailReadFromNetworkAt.get(tail) : undefined;
  if (seeded !== undefined && (at === undefined || seeded > at)) {
    at = seeded;
    lastFullTailRefreshAt.set(sessionId, seeded);
  }
  return Date.now() - (at ?? 0) >= FULL_TAIL_REFRESH_MS;
}

/**
 * Where a delta read starts: the cursor before the oldest row that may still
 * change (the last few rows, any tool call still running, and any input
 * still in delivery or in a running turn). Null when that reaches the start
 * of the held tail, which means read the whole tail.
 */
export function projectionDeltaAnchor(
  tail: AgentSessionProjectionResponse,
): { index: number; cursor: string } | null {
  const items = tail.items;
  let index = Math.max(0, items.length - DELTA_OVERLAP_EVENTS);
  const firstRunning = items.findIndex(
    (item) => item.event?.tool_call_state === "running" || inputMayMove(item),
  );
  if (firstRunning >= 0) index = Math.min(index, firstRunning);
  // Input rows carry no cursor: anchor on the transcript row before them.
  while (index > 0 && isInputItem(items[index - 1])) index -= 1;
  if (index === 0) return null;
  const cursor = items[index - 1]?.event?.cursor;
  return cursor ? { index, cursor } : null;
}

/**
 * Applies a delta (events after the anchor cursor) to the held pages, finding
 * the anchor in the pages as they are now: another refresh may have changed
 * them while this delta was in flight. Returns the pages unchanged when they
 * already hold rows the delta doesn't (a newer refresh landed first), and null
 * when the delta can't be trusted to continue them: another head session,
 * more new events than one page, or the anchor no longer in the tail. A delta
 * from a rebuilt generation continues the held rows like any other: the host
 * read on from the held anchor because that row kept its place.
 */
export function applyProjectionDelta(
  data: InfiniteData<AgentSessionProjectionResponse>,
  delta: AgentSessionProjectionResponse,
  anchorCursor: string,
): InfiniteData<AgentSessionProjectionResponse> | null {
  const tail = data.pages[data.pages.length - 1];
  if (
    !tail ||
    !delta.generation_id ||
    tail.head_session_id !== delta.head_session_id ||
    delta.has_more
  ) {
    return null;
  }
  const tailRevision = revisionOf(tail);
  const deltaRevision = revisionOf(delta);
  // Nothing newer than what is held: already applied, or overtaken. A read
  // at the held revision may still carry newer input rows: a receipt or turn
  // change does not move the transcript revision.
  const sameRevision = tailRevision !== null && deltaRevision !== null && deltaRevision === tailRevision;
  if (tailRevision !== null && deltaRevision !== null && deltaRevision < tailRevision) return data;
  const anchorAt = tail.items.findIndex((item) => item.event?.cursor === anchorCursor);
  if (sameRevision) {
    // Input rows older than the held ones (a read that started before a push
    // landed) would move a send back; the rows at this revision match.
    if (hasOlderInputs(tail, delta)) return data;
    // An anchor the page does not hold: the caller reads the tail instead.
    if (anchorAt < 0) return null;
    const sameInputs = inputSignature(tail.items.slice(anchorAt + 1)) === inputSignature(delta.items);
    if (sameInputs && inputsSeqOf(delta) === inputsSeqOf(tail) && delta.inputs_sig === tail.inputs_sig) return data;
    if (dropsMovingInput(tail.items, anchorAt, delta)) return null;
    const freshTail = withInputsOwed(tail, {
      ...tail,
      items: sameInputs ? tail.items : settleInputItems([...tail.items.slice(0, anchorAt + 1), ...delta.items]),
      inputs_seq: inputsSeqOf(delta),
      inputs_sig: heldInputsSig(tail, anchorAt, delta),
    });
    return { pages: [...data.pages.slice(0, -1), freshTail], pageParams: data.pageParams };
  }
  if (anchorAt < 0) return null;
  const kept = tail.items.slice(0, anchorAt + 1);
  // Held rows the delta lacks mean a newer refresh landed first, unless both
  // revisions are known: then the delta is the newer read (checked above), and
  // the server no longer serves those rows. A Claude settle pass reclassifies a
  // row it hides that way; keeping the held copy here left the page behind its
  // own read, and every later delta from the same anchor was dropped the same
  // way until a full read (dogfood 2026-12-11, rows parked 9-38 s).
  const deltaIsNewer = tailRevision !== null && deltaRevision !== null;
  const deltaKeys = new Set(delta.items.map(projectionItemKey));
  const heldNewer = tail.items
    .slice(anchorAt + 1)
    .some((item) => !isInputItem(item) && !deltaKeys.has(projectionItemKey(item)));
  if (!deltaIsNewer && heldNewer && delta.items.length <= tail.items.length - kept.length) return data;
  if (dropsMovingInput(tail.items, anchorAt, delta)) return null;
  // The tail page keeps its own older-direction cursor; the delta's points newer.
  // A newer transcript wins, rows and inputs; inputs read before ones the
  // page showed are read again.
  const freshTail = withInputsOwed(tail, {
    ...tail,
    generation_id: delta.generation_id,
    items: settleInputItems([...kept, ...delta.items]),
    total: delta.total,
    abandoned_events: delta.abandoned_events,
    transcript_revision: deltaRevision ?? tailRevision,
    inputs_seq: inputsSeqOf(delta),
    inputs_sig: heldInputsSig(tail, anchorAt, delta),
  });
  return { pages: [...data.pages.slice(0, -1), freshTail], pageParams: data.pageParams };
}

/**
 * The receipts fingerprint the tail holds once a delta lands. A held input
 * that may move at or before the anchor keeps the state it was read with
 * (a transcript-only push passes it), so the tail keeps the fingerprint it
 * was read at: a turn change the push's read already saw, whose frame a
 * dropped connection then lost, shows as a changed fingerprint on attach,
 * which reads the whole tail.
 */
function heldInputsSig(
  tail: AgentSessionProjectionResponse,
  anchorAt: number,
  delta: AgentSessionProjectionResponse,
): string | undefined {
  return movingInputThrough(tail, anchorAt) ? tail.inputs_sig : delta.inputs_sig;
}

/**
 * Whether a delta replaces a held input that may still move (after its
 * anchor) without carrying it or a row it became. It moved out of the
 * delta's span (a queued follow-up whose turn started before the delta's
 * rows) or linked to a row there: only the whole tail places it.
 */
function dropsMovingInput(
  held: AgentSessionProjectionResponse["items"],
  anchorAt: number,
  delta: AgentSessionProjectionResponse,
): boolean {
  const carried = new Set(delta.items.flatMap((item) => (isInputItem(item) && item.input ? [inputItemIdentity(item.input)] : [])));
  const echoed = new Set(
    [...held.slice(0, anchorAt + 1), ...delta.items].map((item) => item.event?.input_origin?.client_request_id).filter(Boolean),
  );
  return held.slice(anchorAt + 1).some((item) => {
    const input = item.input;
    if (!input || !inputMayMove(item) || carried.has(inputItemIdentity(input))) return false;
    return !(input.client_request_id && echoed.has(input.client_request_id));
  });
}

/**
 * Whether a held input that may still move stands at or before a pushed
 * delta's anchor: the push replaces only what follows it, so the input would
 * keep its old state. The caller reads from above it instead. Asked only of a
 * push whose burst moved inputs (`inputs_moved`): only a receipt, turn or
 * runtime write changes such an input, and the row that takes a send's place
 * drops it through settleInputItems wherever the page holds it.
 */
function movingInputThrough(tail: AgentSessionProjectionResponse, anchorAt: number): boolean {
  return tail.items.slice(0, anchorAt + 1).some(inputMayMove);
}

/** What the frame that announced a pushed delta said about it. */
export interface PushedDeltaOptions {
  /**
   * The burst held a receipt, turn or runtime change (`inputs_moved`). True
   * when unknown: the push then declines over a held input that may move.
   */
  inputsMoved?: boolean;
}

/** Rows asked for per read when joining held pages to a fresh tail (the server's most). */
const JOIN_READ_ROWS = 1000;
/** Reads one round spends joining held pages to a fresh tail; the next round continues. */
const MAX_JOIN_READS = 5;
/** Reads one round spends re-reading tool calls held above the tail that were still running. */
const MAX_HISTORY_REREADS = 3;
/** Rows each of those reads asks for: the call, and calls started beside it. */
const HISTORY_REREAD_ROWS = 20;

const single = (tail: AgentSessionProjectionResponse): ProjectionPages => ({
  pages: [tail],
  pageParams: [{ anchor: "tail" }],
});

/**
 * The held row a join reads forward from: before the last few rows, or before
 * a tool call in the held tail that is still running, so the rows whose state
 * may have changed are read again. The join keeps this row, so what it reads
 * always starts with a row the page holds, even when the page holds nothing
 * after it. It stays in the tail page where it can: the pages the reader
 * loaded above the tail keep their rows (a running call there is read again
 * on its own, rereadAboveTail).
 */
function joinStart(data: ProjectionPages): ProjectionPages["pages"][number]["items"][number] | null {
  const items = data.pages.flatMap((page) => page.items);
  const tailFrom = items.length - (tailPage(data)?.items.length ?? 0);
  // An empty held tail starts past the last row: read back from the newest held one.
  let index = Math.min(items.length - 1, Math.max(tailFrom, items.length - 1 - DELTA_OVERLAP_EVENTS));
  const firstRunning = items.findIndex((item, at) => at >= tailFrom && item.event?.tool_call_state === "running");
  if (firstRunning >= 0) index = Math.min(index, firstRunning - 1);
  for (let at = index; at >= 0; at -= 1) {
    if (items[at].event?.cursor) return items[at];
  }
  return null;
}

/** A read the host refused because the held cursor's row did not keep its place in a rebuild. */
const isStaleCursor = (error: unknown): boolean => error instanceof ApiError && error.status === 409;

/**
 * What a full tail read joins onto the held pages. A fresh tail that starts
 * inside them needs nothing more. One that starts past them (more new rows
 * arrived than one page holds) is joined by reading forward from the held
 * rows until the fresh tail's first row, so the reader keeps every row they
 * had and nothing between is skipped; a gap too big for one round joins what
 * it read and leaves the tail's revision unknown, so the next round continues
 * from there. A rebuild into another render generation joins the same way:
 * rows keep their ids and the host reads on from a held cursor whose row kept
 * its place. Where none did (another head session, or a rebuild that moved
 * the rows), the join reads back from the fresh tail until it meets a row the
 * page holds. Throws when a read fails: the held pages stay as they are.
 */
async function joinFreshTail(
  sessionId: string,
  branch_mode: "head" | "all",
  held: ProjectionPages,
  fresh: AgentSessionProjectionResponse,
): Promise<{ tail: AgentSessionProjectionResponse } | { reset: ProjectionPages }> {
  const heldTail = tailPage(held);
  // Nothing held to keep: the fresh tail is the transcript.
  if (!held.pages.some((page) => page.items.length > 0)) return { reset: single(fresh) };
  if (!sameTranscript(heldTail, fresh)) return joinBack(sessionId, branch_mode, held, fresh);
  if (stitchProjectionTail(held, fresh)) return { tail: fresh };
  const start = joinStart(held);
  const firstFreshKey = fresh.items[0] ? projectionItemKey(fresh.items[0]) : null;
  if (!start || !firstFreshKey) return joinBack(sessionId, branch_mode, held, fresh);
  // The held row the reads start after: the joined tail starts with it, so it
  // lands on the held pages even when they hold nothing after it.
  const rows: AgentSessionProjectionResponse["items"] = [start];
  let cursor = start.event!.cursor!;
  let last: AgentSessionProjectionResponse | null = null;
  for (let read = 0; read < MAX_JOIN_READS; read += 1) {
    try {
      last = await fetchAgentSessionProjection(sessionId, {
        limit: JOIN_READ_ROWS,
        anchor: "start",
        cursor,
        branch_mode,
      });
    } catch (error) {
      if (read === 0 && isStaleCursor(error)) return joinBack(sessionId, branch_mode, held, fresh);
      throw error;
    }
    if (!sameTranscript(heldTail, last)) throw new Error("head session changed while joining the tail");
    const at = last.items.findIndex((item) => projectionItemKey(item) === firstFreshKey);
    if (at >= 0) {
      rows.push(...last.items.slice(0, at));
      return { tail: { ...fresh, items: [...rows, ...fresh.items], next_cursor: rows[0]?.event?.cursor ?? fresh.next_cursor } };
    }
    rows.push(...last.items);
    if (!last.has_more || !last.next_cursor) {
      // Read to the end without meeting the fresh tail's first row: these rows
      // are the newer read of the same span.
      return { tail: { ...fresh, items: rows, transcript_revision: last.transcript_revision ?? fresh.transcript_revision } };
    }
    cursor = last.next_cursor;
  }
  // More rows than one round reads: join what was read, and leave the
  // revision unknown so the transcript lane reads again from its end.
  return { tail: { ...fresh, items: rows, transcript_revision: null } };
}

/**
 * Joins a fresh tail to held pages it shares no usable cursor with (another
 * head session, or a rebuild that moved the rows so the host refuses every
 * held cursor), by id: reads back from the fresh tail until it reaches the
 * oldest row the page holds, so every held row comes back with a cursor that
 * reads. A round that runs out first keeps the held rows above the oldest one
 * it met, and newer copies from there; one that meets none, or reads another
 * head session, shows what it read. Throws when a read fails: the held pages
 * stay as they are and the next round reads again.
 */
async function joinBack(
  sessionId: string,
  branch_mode: "head" | "all",
  held: ProjectionPages,
  fresh: AgentSessionProjectionResponse,
): Promise<{ reset: ProjectionPages }> {
  const heldKeys = new Set(held.pages.flatMap((page) => page.items.map(projectionItemKey)));
  const oldest = held.pages.flatMap((page) => page.items).find((item) => item.event?.cursor);
  const oldestKey = oldest ? projectionItemKey(oldest) : null;
  const above: AgentSessionProjectionResponse[] = [];
  let top = fresh;
  const reached = () => oldestKey !== null && [top, ...above].some((page) => page.items.some((item) => projectionItemKey(item) === oldestKey));
  for (let read = 0; read < MAX_JOIN_READS && !reached(); read += 1) {
    if (!top.has_more || !top.next_cursor) break;
    top = await fetchAgentSessionProjection(sessionId, {
      limit: JOIN_READ_ROWS,
      anchor: "tail",
      cursor: top.next_cursor,
      branch_mode,
    });
    if (top.head_session_id !== fresh.head_session_id || top.items.length === 0) break;
    above.unshift(top);
  }
  const readBack = (): ProjectionPages =>
    above.length === 0
      ? single(fresh)
      : {
          pages: [{ ...above[0], items: above.flatMap((page) => page.items) }, fresh],
          pageParams: [{ anchor: "tail", cursor: fresh.next_cursor ?? undefined }, { anchor: "tail" }],
        };
  if (reached() || !sameTranscript(tailPage(held), fresh)) return { reset: readBack() };
  const rows = [...above.flatMap((page) => page.items), ...fresh.items];
  const at = rows.findIndex((item) => heldKeys.has(projectionItemKey(item)));
  const joined = at >= 0 ? stitchProjectionTail(held, { ...fresh, items: rows.slice(at) }) : null;
  return { reset: joined ?? readBack() };
}

async function refreshTailInFull(
  queryClient: QueryClient,
  sessionId: string,
  queryKey: ProjectionInfiniteKey,
): Promise<boolean> {
  lastFullTailRefreshAt.set(sessionId, Date.now());
  const { limit, branch_mode } = queryKey[2];
  let freshTail: AgentSessionProjectionResponse;
  try {
    freshTail = await fetchAgentSessionProjection(sessionId, { limit, anchor: "tail", branch_mode });
  } catch {
    // Keep what is on screen; the caller decides whether to ask again.
    return false;
  }
  tailReadFromNetworkAt.set(freshTail, Date.now());
  const held = queryClient.getQueryData<ProjectionPages>(queryKey);
  let joined: Awaited<ReturnType<typeof joinFreshTail>> = { tail: freshTail };
  if (held && held.pages.length > 0 && !isOlderThanHeld(tailPage(held), freshTail)) {
    try {
      joined = await joinFreshTail(sessionId, branch_mode, held, freshTail);
    } catch {
      return false;
    }
  }
  let landed = true;
  queryClient.setQueryData<ProjectionPages>(queryKey, (current) => {
    if (!current || current.pages.length === 0) return single(freshTail);
    if (isOlderThanHeld(tailPage(current), freshTail)) return current;
    const next =
      "reset" in joined
        ? joined.reset
        : (stitchProjectionTail(current, joined.tail) ?? stitchProjectionTail(current, freshTail));
    // The held pages moved while the join read and no longer fit it: keep
    // them, and let the next round read again.
    if (!next) {
      landed = false;
      return current;
    }
    const heldTail = tailPage(current);
    const nextTail = tailPage(next);
    if (!heldTail || !nextTail) return next;
    const marked = withInputsOwed(heldTail, nextTail);
    return marked === nextTail ? next : { ...next, pages: [...next.pages.slice(0, -1), marked] };
  });
  if (!landed) return false;
  return rereadAboveTail(queryClient, sessionId, queryKey, null);
}

/**
 * Rows held above the tail window whose state can still change: tool calls
 * that were still running when their rows slid out of it, and inputs that may
 * move (a send in delivery, a wake waiting for its turn). A full tail read or
 * a delta never reads them again, so without this a call that finished later
 * kept its spinner, and an input its old state, until a reload. Re-reads each
 * (every running call, or those a new row names by tool_call_id, and every
 * moving input) and puts what the read serves in place, a few reads per round.
 * True once every moving input held above the tail was read again this pass
 * (inputRereadPasses); false while one was not (the round's reads ran out,
 * or one failed): the round has not landed for inputs, and the caller reads
 * again, starting with the inputs read least recently.
 */
function rereadAboveTail(
  queryClient: QueryClient,
  sessionId: string,
  queryKey: ProjectionInfiniteKey,
  only: Set<string> | null,
): Promise<boolean> {
  // One at a time per view: a re-read that starts later reads a state at
  // least as new, and lands after the one before it. Two at once (a push's
  // and a round's) could land in reverse and put an older state back.
  const key = JSON.stringify(queryKey);
  const run = (rereadsRunning.get(key) ?? Promise.resolve(true))
    .catch(() => true)
    .then(() => rereadAboveTailNow(queryClient, sessionId, queryKey, only));
  rereadsRunning.set(key, run);
  const done = () => {
    if (rereadsRunning.get(key) === run) rereadsRunning.delete(key);
  };
  run.then(done, done);
  return run;
}

/** The re-read of each view now running, or queued last (rereadAboveTail), by query key. */
const rereadsRunning = new Map<string, Promise<boolean>>();

async function rereadAboveTailNow(
  queryClient: QueryClient,
  sessionId: string,
  queryKey: ProjectionInfiniteKey,
  only: Set<string> | null,
): Promise<boolean> {
  const { branch_mode } = queryKey[2];
  type Item = ProjectionPages["pages"][number]["items"][number];
  const view = queryClient.getQueryCache().find({ queryKey, exact: true });
  const pass = (view && inputRereadPasses.get(view)) ?? { from: ++inputRereadClock, readAt: new Map<string, number>() };
  if (view) inputRereadPasses.set(view, pass);
  const lastRead = (item: Item) => pass.readAt.get(projectionItemKey(item)) ?? 0;
  const owed = (item: Item) => inputMayMove(item) && lastRead(item) < pass.from;
  const tried = new Set<string>();
  const wanted = (item: Item) => {
    if (tried.has(projectionItemKey(item))) return false;
    if (inputMayMove(item)) return owed(item);
    const event = item.event;
    if (event?.tool_call_state !== "running") return false;
    return only === null || (event.tool_call_id != null && only.has(event.tool_call_id));
  };
  for (let read = 0; read < MAX_HISTORY_REREADS; read += 1) {
    const data = queryClient.getQueryData<ProjectionPages>(queryKey);
    const tail = tailPage(data);
    if (!data || !tail || data.pages.length < 2) break;
    const above = data.pages.slice(0, -1).flatMap((page) => page.items);
    // The row read least recently first (a call, or an input not read this
    // pass), in page order.
    let at = -1;
    above.forEach((item, index) => {
      if (wanted(item) && (at < 0 || lastRead(item) < lastRead(above[at]))) at = index;
    });
    if (at < 0) break;
    const startedAt = ++inputRereadClock;
    let before = at - 1;
    while (before >= 0 && !above[before].event?.cursor) before -= 1;
    let after = at + 1;
    const rows = [...above, ...tail.items];
    while (after < rows.length && !rows[after].event?.cursor) after += 1;
    let page: AgentSessionProjectionResponse;
    let from: ReadFrom;
    try {
      if (before >= 0) {
        from = { after: above[before].event!.cursor! };
        page = await fetchAgentSessionProjection(sessionId, {
          limit: HISTORY_REREAD_ROWS,
          anchor: "start",
          cursor: from.after,
          branch_mode,
        });
      } else if (after < rows.length) {
        from = { before: rows[after].event!.cursor! };
        page = await fetchAgentSessionProjection(sessionId, {
          limit: after - at,
          anchor: "tail",
          cursor: from.before,
          branch_mode,
        });
      } else {
        // No row to read it from: nothing more to do for it this pass.
        tried.add(projectionItemKey(above[at]));
        pass.readAt.set(projectionItemKey(above[at]), startedAt);
        continue;
      }
    } catch {
      break;
    }
    // A row this read covered and that may still change is not read again
    // this round; an input, not again this pass, but only once the read is
    // in place (a page that moved meanwhile leaves it owed).
    let applied = false;
    queryClient.setQueryData<ProjectionPages>(queryKey, (current) => {
      const next = replaceAboveTail(current, page, from);
      applied = next !== null;
      return next ?? current;
    });
    for (const item of [above[at], ...page.items]) {
      tried.add(projectionItemKey(item));
      if (applied && isInputItem(item)) pass.readAt.set(projectionItemKey(item), startedAt);
    }
  }
  const held = (queryClient.getQueryData<ProjectionPages>(queryKey)?.pages.slice(0, -1) ?? []).flatMap((page) => page.items);
  if (!held.some(owed)) {
    if (view) inputRereadPasses.delete(view);
    return true;
  }
  const moving = new Set(held.filter(inputMayMove).map(projectionItemKey));
  for (const key of pass.readAt.keys()) if (!moving.has(key)) pass.readAt.delete(key);
  return false;
}

/**
 * Re-reads of the moving inputs held above each view's tail, by the view's
 * query (a removed query takes its pass with it): when the pass began
 * (`from`) and when each input's last re-read started, on one clock. An
 * input re-read after `from` is done for the pass. A round that runs out of
 * reads leaves the pass open, and the next round reads only the rest; the
 * pass closes once none is left, and the next round starts another.
 */
type InputRereadPass = { from: number; readAt: Map<string, number> };
const inputRereadPasses = new WeakMap<object, InputRereadPass>();
let inputRereadClock = 0;

/**
 * A change that may have moved inputs (a frame, a push the page declined):
 * re-reads of the inputs held above the tail that started before now no
 * longer count, so an open pass reads them again.
 */
export function markInputsAboveTailStale(queryClient: QueryClient, sessionId: string): void {
  for (const query of projectionInfiniteQueries(queryClient, sessionId)) {
    const pass = inputRereadPasses.get(query);
    if (pass) pass.from = ++inputRereadClock;
  }
}

/**
 * Calls `listener` when an older page read by scrolling back lands in one of
 * the session's views and leaves something to read. TanStack builds that
 * result from the pages held when the read began, so a write that landed
 * meanwhile (a pushed delta, a tail read, a re-read above the tail) is undone
 * (`undone`: read the whole tail again). And the page's own input rows are as
 * old as its read, which a turn change may have passed before it landed:
 * while an input above the tail may move, read them.
 */
export function watchScrollBack(
  queryClient: QueryClient,
  sessionId: string,
  listener: (undone: boolean) => void,
): () => void {
  // Each view's data as of its last change, whether a read back is running,
  // and whether a write changed the data since it began, by query.
  const views = new WeakMap<object, { data: unknown; reading: boolean; wrote: boolean }>();
  // A read back already running when the watch began (the page's effect
  // started again mid-read): what landed before is unknown, so it counts as
  // undone.
  for (const query of projectionInfiniteQueries(queryClient, sessionId)) {
    if (query.state.fetchStatus !== "idle" && query.state.fetchMeta?.fetchMore?.direction === "backward") {
      views.set(query, { data: query.state.data, reading: true, wrote: true });
    }
  }
  return queryClient.getQueryCache().subscribe((event) => {
    if (event.type !== "updated") return;
    const { query, action } = event;
    if (query.queryKey[0] !== "agent-session-projection-infinite" || query.queryKey[1] !== sessionId) return;
    const view = views.get(query) ?? { data: query.state.data, reading: false, wrote: false };
    views.set(query, view);
    const changed = query.state.data !== view.data;
    view.data = query.state.data;
    const backward = query.state.fetchMeta?.fetchMore?.direction === "backward";
    if (action.type === "fetch") {
      view.reading = backward;
      view.wrote = false;
      return;
    }
    if (action.type === "error") view.reading = false;
    if (action.type !== "success") return;
    if (action.manual) {
      if (view.reading && changed) view.wrote = true;
      return;
    }
    if (!backward || !view.reading) return;
    const undone = view.wrote;
    view.reading = false;
    view.wrote = false;
    const pages = (query.state.data as ProjectionPages | undefined)?.pages ?? [];
    if (!undone && !pages.slice(0, -1).some((page) => page.items.some(inputMayMove))) return;
    // Not inside the cache's own notification.
    queueMicrotask(() => listener(undone));
  });
}

/** Listeners for older pages put back above a session's tail from the device's cache. */
const olderPagesRestoredListeners = new Map<string, Set<() => void>>();

/**
 * Older pages came back above a session's tail from the device's cache
 * (transcriptPersistence): inputs on them that may move were never read by
 * this page, and the page showing the session owes them a read.
 */
export function noteOlderPagesRestored(sessionId: string): void {
  for (const listener of [...(olderPagesRestoredListeners.get(sessionId) ?? [])]) listener();
}

/** Calls `listener` whenever older pages come back above the session's tail from the device's cache. */
export function watchOlderPagesRestored(sessionId: string, listener: () => void): () => void {
  const listeners = olderPagesRestoredListeners.get(sessionId) ?? new Set<() => void>();
  listeners.add(listener);
  olderPagesRestoredListeners.set(sessionId, listeners);
  return () => {
    listeners.delete(listener);
    if (listeners.size === 0) olderPagesRestoredListeners.delete(sessionId);
  };
}

/**
 * Whether a page above the tail holds a moving input that the current pass
 * has not read (or no pass is open): after a round that did not land, the
 * caller owes it a read, and the pass closing ends the debt.
 */
export function inputsAboveTailUnread(queryClient: QueryClient, sessionId: string): boolean {
  return projectionInfiniteQueries(queryClient, sessionId).some((query) => {
    const pass = inputRereadPasses.get(query);
    const data = query.state.data as ProjectionPages | undefined;
    return (data?.pages.slice(0, -1) ?? []).some((page) =>
      page.items.some(
        (item) => inputMayMove(item) && (pass === undefined || (pass.readAt.get(projectionItemKey(item)) ?? 0) < pass.from),
      ),
    );
  });
}

/** Where a re-read above the tail read from: forward after a cursor row, or back before one. */
type ReadFrom = { after: string } | { before: string };

/**
 * Puts what a re-read serves in place above the tail (the tail has its own
 * reads). Rows take their newer copies. In the span the read covers, from
 * the row it read after (or up to the row it read before) to the last row it
 * returned, the inputs become exactly the ones the read served there: one it
 * no longer serves (linked to its row, or moved) goes, and one it now serves
 * comes in, after the row it follows. One that went and that no row in the
 * read carries moved (a wake goes to where its turn started, the newest rows):
 * unless the tail was read as late as this read, its inputs are owed a read
 * at this read's inputs_seq (withInputsOwed), which places it. Null when the
 * read cannot go in place: another transcript, or held pages that no longer
 * hold the row it read from.
 */
function replaceAboveTail(
  current: ProjectionPages | undefined,
  read: AgentSessionProjectionResponse,
  from: ReadFrom,
): ProjectionPages | null {
  const tail = tailPage(current);
  if (!current || !tail || !sameTranscript(tail, read)) return null;
  type Item = AgentSessionProjectionResponse["items"][number];
  const abovePages = current.pages.slice(0, -1);
  const held = abovePages.flatMap((page) => page.items);
  const heldAt = new Map<string, number>();
  held.forEach((item, index) => {
    if (!isInputItem(item)) heldAt.set(projectionItemKey(item), index);
  });
  const newer = new Map(read.items.filter((item) => !isInputItem(item)).map((item) => [projectionItemKey(item), item]));

  // The held span [start, end) the read covers, and its inputs by the row
  // they follow (OPEN: before its first row; CLOSE: just before `end`).
  const OPEN = "\u0000open";
  const CLOSE = "\u0000close";
  const served = new Map<string, Item[]>();
  const serve = (key: string, item: Item) => served.set(key, [...(served.get(key) ?? []), item]);
  let start: number;
  let end: number;
  if ("after" in from) {
    const r = held.findIndex((item) => item.event?.cursor === from.after);
    if (r < 0) return null;
    const inTail = new Set(tail.items.filter((item) => !isInputItem(item)).map(projectionItemKey));
    start = r + 1;
    end = start;
    let lastRow = OPEN;
    let pending: Item[] = [];
    for (const item of read.items) {
      if (isInputItem(item)) {
        pending.push(item);
        continue;
      }
      const key = projectionItemKey(item);
      for (const input of pending) serve(lastRow, input);
      pending = [];
      // Past the rows held above the tail: the read covers them all.
      if (inTail.has(key)) {
        end = held.length;
        break;
      }
      const at = heldAt.get(key);
      if (at === undefined) continue;
      lastRow = key;
      end = at + 1;
    }
    // Inputs after the last row the read returned stand past what it covers.
  } else {
    const c = held.findIndex((item) => item.event?.cursor === from.before);
    end = c < 0 ? held.length : c;
    const firstHeld = read.items.find((item) => !isInputItem(item) && heldAt.has(projectionItemKey(item)));
    start = firstHeld ? heldAt.get(projectionItemKey(firstHeld))! : 0;
    let lastRow: string | null = null;
    let trailing: Item[] = [];
    for (const item of read.items) {
      if (!isInputItem(item)) {
        lastRow = projectionItemKey(item);
        trailing = [];
      } else if (lastRow !== null && heldAt.has(lastRow)) {
        serve(lastRow, item);
      } else {
        trailing.push(item);
      }
    }
    // After rows older than every held one, the inputs that close the read
    // stand just before the row it read before.
    served.set(CLOSE, trailing);
  }

  const swap = (item: Item) => (isInputItem(item) ? item : (newer.get(projectionItemKey(item)) ?? item));
  const placed = new Set<string>();
  for (const inputs of served.values()) for (const item of inputs) if (item.input) placed.add(inputItemIdentity(item.input));
  const linked = new Set(read.items.map((item) => item.event?.input_origin?.client_request_id).filter(Boolean));
  const moved = held
    .slice(start, end)
    .some(
      (item) =>
        isInputItem(item) &&
        item.input &&
        !placed.has(inputItemIdentity(item.input)) &&
        !(item.input.client_request_id && linked.has(item.input.client_request_id)),
    );
  const readSeq = inputsSeqOf(read);
  // Inputs the tail holds, or is owed, as of this commit.
  const tailAt = Math.max(inputsSeqOf(tail) ?? Number.NEGATIVE_INFINITY, tail.inputs_owed_seq ?? Number.NEGATIVE_INFINITY);
  const owedTail = moved && readSeq !== null && tailAt < readSeq ? { ...tail, inputs_owed_seq: readSeq } : tail;
  const out: Item[] = held.slice(0, start).map(swap);
  out.push(...(served.get(OPEN) ?? []));
  for (const item of held.slice(start, end)) {
    if (isInputItem(item)) continue;
    out.push(swap(item));
    out.push(...(served.get(projectionItemKey(item)) ?? []));
  }
  out.push(...(served.get(CLOSE) ?? []));
  out.push(...held.slice(end).map(swap));

  // Back onto the pages: a row stays on its page, and an input goes with the row before it.
  const pageOf = new Map<string, number>();
  abovePages.forEach((page, index) => {
    for (const item of page.items) if (!isInputItem(item)) pageOf.set(projectionItemKey(item), index);
  });
  const items: Item[][] = abovePages.map(() => []);
  let on = 0;
  for (const item of out) {
    if (!isInputItem(item)) on = pageOf.get(projectionItemKey(item)) ?? on;
    items[on].push(item);
  }
  let changed = owedTail !== tail;
  const pages = current.pages.map((page, index) => {
    if (index === current.pages.length - 1) return owedTail;
    const next = settleInputItems(items[index]);
    if (next.length === page.items.length && next.every((item, at) => item === page.items[at])) return page;
    changed = true;
    return { ...page, items: next };
  });
  return changed ? { pages, pageParams: current.pageParams } : current;
}

/** Whether a page above the tail holds an input that may move (rereadAboveTail reads it). */
function movingInputAboveTail(data: ProjectionPages | undefined): boolean {
  return (data?.pages.slice(0, -1) ?? []).some((page) => page.items.some(inputMayMove));
}

/**
 * Whether a held page above the tail holds an input that may move. A push
 * carries the tail only, so a change that settles such an input (its turn
 * ends, a wake's turn starts) reaches that page only through a read.
 */
export function inputsAboveTailMayMove(queryClient: QueryClient, sessionId: string): boolean {
  return projectionInfiniteQueries(queryClient, sessionId).some((query) =>
    movingInputAboveTail(query.state.data as ProjectionPages | undefined),
  );
}

/** The tool calls new rows name, when one of them is held above the tail as still running. */
function runningAboveTailNamedBy(
  data: ProjectionPages | undefined,
  rows: AgentSessionProjectionResponse["items"],
): Set<string> | null {
  if (!data || data.pages.length < 2) return null;
  const running = new Set<string>();
  for (const page of data.pages.slice(0, -1)) {
    for (const item of page.items) {
      const id = item.event?.tool_call_state === "running" ? item.event.tool_call_id : null;
      if (id) running.add(id);
    }
  }
  if (running.size === 0) return null;
  const named = new Set<string>();
  for (const item of rows) {
    const id = item.event?.tool_call_id;
    if (id && running.has(id)) named.add(id);
  }
  return named.size > 0 ? named : null;
}

function isDeadlineAbort(error: unknown): boolean {
  return error instanceof DOMException && (error.name === "TimeoutError" || error.name === "AbortError");
}

/**
 * Brings a session's transcript up to date after a wake or a send.
 *
 * It reads only events after the newest settled row it already holds (a
 * delta) and splices them onto the tail, keeping every page the reader
 * scrolled up through. A plain invalidation would refetch an infinite query
 * from its oldest stored page and then stop, dropping the live tail. The
 * whole tail is read instead when there is nothing to anchor on, when the
 * delta can't continue the held pages, once a minute as a correction, or
 * when the caller asks (`whole`: a delta round landed and left the page
 * behind what was reported before it started). A round that leaves the tail
 * owing its inputs a read (heldInputsBehind) reads once more at once, for
 * every caller; one that still owes after that is the caller's to retry.
 * True when every read landed, inputs above the tail included.
 */
export async function refreshAgentSessionProjectionTail(
  queryClient: QueryClient,
  sessionId: string,
  { whole = false }: { whole?: boolean } = {},
): Promise<boolean> {
  const landed = await refreshTailOnce(queryClient, sessionId, whole);
  if (!heldInputsBehind(queryClient, sessionId)) return landed;
  return (await refreshTailOnce(queryClient, sessionId, false)) && landed;
}

/**
 * Whether the input rows held for a session were drawn from the receipts a
 * fingerprint names (`inputs_sig`, as every read stamps it and the stream
 * reports it when it attaches): input rows change at the held revision, so
 * this, not the revision, says whether a change came between the read and
 * the attach. Null while nothing is held. A tail without a fingerprint, or no
 * fingerprint to compare, does not match: the caller reads.
 */
export function heldInputsMatch(queryClient: QueryClient, sessionId: string, sig: string | null | undefined): boolean | null {
  const tails = projectionInfiniteQueries(queryClient, sessionId)
    .map((query) => tailPage(query.state.data as ProjectionPages | undefined))
    .filter((tail): tail is AgentSessionProjectionResponse => tail !== undefined);
  if (tails.length === 0) return null;
  return typeof sig === "string" && tails.every((tail) => tail.inputs_sig === sig);
}

async function refreshTailOnce(queryClient: QueryClient, sessionId: string, whole: boolean): Promise<boolean> {
  const results = await Promise.all(
    projectionInfiniteQueries(queryClient, sessionId).map(async (query): Promise<boolean> => {
      const queryKey = query.queryKey as ProjectionInfiniteKey;
      const data = query.state.data as InfiniteData<AgentSessionProjectionResponse> | undefined;
      const tail = tailPage(data);
      const anchor = tail?.generation_id ? projectionDeltaAnchor(tail) : null;
      const fullDue = whole || fullTailReadDue(sessionId, tail);
      if (!data || !anchor || fullDue) {
        return refreshTailInFull(queryClient, sessionId, queryKey);
      }
      const { limit, branch_mode } = queryKey[2];
      let delta: AgentSessionProjectionResponse;
      try {
        delta = await fetchAgentSessionProjection(sessionId, {
          limit,
          anchor: "start",
          cursor: anchor.cursor,
          branch_mode,
        });
      } catch (error) {
        // A read that ran out its deadline would only run out another one:
        // give up this round and let the next revision start a fresh one.
        if (isDeadlineAbort(error)) return false;
        // A stale generation (409) or an outage: read the whole tail instead.
        return refreshTailInFull(queryClient, sessionId, queryKey);
      }
      let applied = false;
      queryClient.setQueryData<InfiniteData<AgentSessionProjectionResponse>>(queryKey, (current) => {
        if (!current) return current;
        const next = applyProjectionDelta(current, delta, anchor.cursor);
        applied = next !== null;
        return next ?? current;
      });
      if (!applied) return refreshTailInFull(queryClient, sessionId, queryKey);
      const held = queryClient.getQueryData<ProjectionPages>(queryKey);
      const named = runningAboveTailNamedBy(held, delta.items);
      if (named || movingInputAboveTail(held)) return rereadAboveTail(queryClient, sessionId, queryKey, named ?? new Set());
      return true;
    }),
  );
  return results.every(Boolean);
}

/**
 * Applies the newest rows the workspace stream pushed after an ingest wake,
 * instead of reading them back. True when every held transcript took them;
 * false sends the caller to refreshAgentSessionProjectionTail, which reads
 * over HTTP: a branch-mode "all" view (the push carries head rows), a pushed
 * anchor the held tail does not reach, a running tool call or an input that
 * may still move at or before that anchor (its state may still change, and
 * the push would not carry it), or the once-a-minute full read that corrects
 * drift.
 * `pushedProjectionDeltaMayApply` asks the questions that need no delta, so
 * a caller that already knows the answer is no reads over HTTP at once.
 */
export function pushedProjectionDeltaMayApply(queryClient: QueryClient, sessionId: string): boolean {
  const queries = projectionInfiniteQueries(queryClient, sessionId);
  return (
    queries.length > 0 &&
    queries.every((query) => {
      const queryKey = query.queryKey as ProjectionInfiniteKey;
      const data = query.state.data as InfiniteData<AgentSessionProjectionResponse> | undefined;
      const tail = data?.pages[data.pages.length - 1];
      return (
        Boolean(tail?.items.some((item) => item.event?.cursor)) &&
        queryKey[2]?.branch_mode === "head" &&
        !fullTailReadDue(sessionId, tail)
      );
    })
  );
}

export function applyPushedProjectionDelta(
  queryClient: QueryClient,
  sessionId: string,
  delta: AgentSessionProjectionResponse & { anchor_cursor: string },
  { inputsMoved = true }: PushedDeltaOptions = {},
): boolean {
  const queries = projectionInfiniteQueries(queryClient, sessionId);
  if (queries.length === 0) return false;
  const plans = queries.map((query) => {
    const queryKey = query.queryKey as ProjectionInfiniteKey;
    const data = query.state.data as InfiniteData<AgentSessionProjectionResponse> | undefined;
    const tail = data?.pages[data.pages.length - 1];
    if (!data || !tail || queryKey[2]?.branch_mode !== "head") return null;
    if (fullTailReadDue(sessionId, tail)) return null;
    const anchorAt = tail.items.findIndex((item) => item.event?.cursor === delta.anchor_cursor);
    if (anchorAt < 0) return null;
    const firstRunning = tail.items.findIndex((item) => item.event?.tool_call_state === "running");
    if (firstRunning >= 0 && firstRunning <= anchorAt) return null;
    if (inputsMoved && movingInputThrough(tail, anchorAt)) return null;
    return queryKey;
  });
  if (plans.some((plan) => plan === null)) return false;
  let applied = true;
  for (const queryKey of plans as ProjectionInfiniteKey[]) {
    queryClient.setQueryData<InfiniteData<AgentSessionProjectionResponse>>(queryKey, (current) => {
      if (!current) {
        applied = false;
        return current;
      }
      const next = applyProjectionDelta(current, delta, delta.anchor_cursor);
      if (next === null) applied = false;
      return next ?? current;
    });
    // A pushed row may finish a call held above the tail: read that call again.
    const named = runningAboveTailNamedBy(queryClient.getQueryData(queryKey), delta.items);
    if (named) void rereadAboveTail(queryClient, sessionId, queryKey, named);
  }
  return applied;
}

/**
 * Whether a held page holds an input whose row can still change: a runtime
 * wake may have moved it, and the server could not push a delta for it. Every
 * held page counts: a wake waiting for its turn can sit on an older one.
 */
export function heldInputsMayMove(queryClient: QueryClient, sessionId: string): boolean {
  return projectionInfiniteQueries(queryClient, sessionId).some((query) =>
    ((query.state.data as InfiniteData<AgentSessionProjectionResponse> | undefined)?.pages ?? []).some((page) =>
      page.items.some(inputMayMove),
    ),
  );
}

/**
 * A pushed delta at the revision the page already holds: the transcript rows
 * are the ones held, but a receipt or turn change moved an input row (a send
 * started, failed or was taken back). Only the input rows are taken from it;
 * a page at another revision leaves it (an older push, or a read under way).
 * False sends the caller to read the tail: a view of every branch (the push
 * carries head rows only), or a held transcript at that revision that lacks
 * the delta's anchor.
 */
export function applyPushedInputRows(
  queryClient: QueryClient,
  sessionId: string,
  delta: AgentSessionProjectionResponse & { anchor_cursor: string },
  { inputsMoved = true }: PushedDeltaOptions = {},
): boolean {
  let applied = true;
  for (const query of projectionInfiniteQueries(queryClient, sessionId)) {
    const queryKey = query.queryKey as ProjectionInfiniteKey;
    if (queryKey[2]?.branch_mode !== "head") {
      applied = false;
      continue;
    }
    queryClient.setQueryData<InfiniteData<AgentSessionProjectionResponse>>(queryKey, (current) => {
      const tail = tailPage(current);
      if (!current || !tail || revisionOf(tail) !== revisionOf(delta)) return current;
      const anchorAt = tail.items.findIndex((item) => item.event?.cursor === delta.anchor_cursor);
      if (inputsMoved && anchorAt >= 0 && movingInputThrough(tail, anchorAt)) {
        applied = false;
        return current;
      }
      const next = applyProjectionDelta(current, delta, delta.anchor_cursor);
      if (next === null) applied = false;
      return next ?? current;
    });
  }
  return applied;
}

/** The rows one ingest commit added, as the wake carries them (`SessionWakeRows`). */
export interface WakeRows extends AgentSessionProjectionResponse {
  base_revision: number;
  transcript_revision: number;
  tool_states: Record<string, string>;
  events_added: number;
}

/**
 * Whether the rows a wake carries can be applied to the held transcript, and
 * why not. "behind": the page holds an older revision than the one these rows
 * follow (an earlier wake is still on its way, or a read is). Every other
 * reason means the rows can't be trusted to continue what is held and the
 * page reads instead.
 */
export type WakeRowsOutcome =
  | { applied: true; fullReadDue: boolean }
  | { applied: false; reason: string };

function wakeRowsRefusal(tail: AgentSessionProjectionResponse, rows: WakeRows): string | null {
  if (!rows.generation_id) return "generation";
  if (tail.head_session_id !== rows.head_session_id || (tail.path_session_ids?.length ?? 1) > 1) return "stitched";
  const held = revisionOf(tail);
  if (held === null) return "no_revision";
  if (held < rows.base_revision) return "behind";
  if (held !== rows.base_revision) return "revision";
  // A notice placed after the last row (an error, a sleep, a failed turn) is
  // placed by time on a read, possibly among the new rows.
  // Input rows are not placed by time; the rows append before tail inputs.
  const last = [...tail.items].reverse().find((item) => !isInputItem(item));
  if (last && !last.event?.cursor) return "notice_tail";
  const firstAt = rows.items.length > 0 ? Date.parse(rows.items[0].timestamp) : Number.NaN;
  const heldKeys = new Set<string>();
  for (const item of tail.items) {
    const event = item.event;
    if (!event) continue;
    heldKeys.add(projectionItemKey(item));
    // A provisional call row is finished or replaced by whatever follows it.
    if (event.item?.kind === "tool_start") return "tool_start";
    // A turn end anchors to the newest reply at or before it: a new row that
    // early may take it over on a read.
    const endedAt = event.turn_end?.ended_at ? Date.parse(event.turn_end.ended_at) : Number.NaN;
    if (Number.isFinite(endedAt) && Number.isFinite(firstAt) && endedAt >= firstAt) return "turn_end";
  }
  if (rows.items.some((item) => heldKeys.has(projectionItemKey(item)))) return "already_held";
  return null;
}

/**
 * Applies the rows an ingest wake carried, in every held view of the session,
 * or none: the rows continue the transcript only when the page holds exactly
 * the revision they follow (`base_revision`), and then they move it to the
 * next (`transcript_revision`). Held calls the commit finished take their new
 * state, as a read now shows them. Rows already covered (the page is at or
 * past their revision) apply as nothing.
 */
export function applyWakeRows(
  queryClient: QueryClient,
  sessionId: string,
  rows: WakeRows,
): WakeRowsOutcome {
  const queries = projectionInfiniteQueries(queryClient, sessionId);
  if (queries.length === 0) return { applied: false, reason: "no_view" };
  const held = heldTranscriptRevision(queryClient, sessionId);
  if (held !== null && held >= rows.transcript_revision) return { applied: true, fullReadDue: false };
  let fullReadDue = false;
  const plans: ProjectionInfiniteKey[] = [];
  for (const query of queries) {
    const queryKey = query.queryKey as ProjectionInfiniteKey;
    const data = query.state.data as InfiniteData<AgentSessionProjectionResponse> | undefined;
    const tail = tailPage(data);
    if (!data || !tail) return { applied: false, reason: "no_tail" };
    if (queryKey[2]?.branch_mode !== "head") return { applied: false, reason: "all_branches" };
    const refusal = wakeRowsRefusal(tail, rows);
    if (refusal) return { applied: false, reason: refusal };
    fullReadDue = fullReadDue || fullTailReadDue(sessionId, tail);
    plans.push(queryKey);
  }
  const states = rows.tool_states ?? {};
  // A call the commit finished reads finished on whichever page holds it.
  const withStates = (page: AgentSessionProjectionResponse): AgentSessionProjectionResponse => {
    let changed = false;
    const items = page.items.map((item) => {
      const event = item.event;
      const state = event?.tool_name && event.tool_call_id ? states[event.tool_call_id] : undefined;
      if (!event || !state || event.tool_call_state === state) return item;
      changed = true;
      return { ...item, event: { ...event, tool_call_state: state as typeof event.tool_call_state } };
    });
    return changed ? { ...page, items } : page;
  };
  for (const queryKey of plans) {
    queryClient.setQueryData<InfiniteData<AgentSessionProjectionResponse>>(queryKey, (current) => {
      const tail = tailPage(current);
      if (!current || !tail) return current;
      const freshTail: AgentSessionProjectionResponse = {
        ...tail,
        generation_id: rows.generation_id,
        items: settleInputItems([...withStates(tail).items, ...rows.items]),
        total: (tail.total ?? 0) + (rows.events_added ?? 0),
        transcript_revision: rows.transcript_revision,
      };
      // Wake rows bring no inputs: the page keeps its inputs, their
      // inputs_seq (a later read with older receipts still loses to them)
      // and any read they are owed.
      return { pages: [...current.pages.slice(0, -1).map(withStates), freshTail], pageParams: current.pageParams };
    });
    // A row naming a call held above the tail that the states did not
    // settle: read that call again.
    const named = runningAboveTailNamedBy(queryClient.getQueryData(queryKey), rows.items);
    if (named) void rereadAboveTail(queryClient, sessionId, queryKey, named);
  }
  return { applied: true, fullReadDue };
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
