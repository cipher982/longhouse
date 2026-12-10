import {
  InfiniteQueryObserver,
  QueryObserver,
  type InfiniteData,
  type QueryClient,
} from "@tanstack/react-query";
import {
  agentSessionProjectionPagesOptions,
  agentSessionWorkspaceQueryOptions,
  refreshAgentSessionProjectionTail,
} from "@/shared/api/useAgentSessions";
import type {
  AgentSessionProjectionResponse,
  TimelineSessionsListResponse,
} from "@/shared/api/agents";

/**
 * Keeps the transcripts of the listed sessions current while they are not
 * open, so switching to one paints what the session looks like now instead
 * of what it looked like when it was last open.
 *
 * The session lists (rail, Timeline) already follow every session over their
 * own stream, and each listed row carries the session's transcript revision.
 * When a followed session's listed revision moves past the one seen at its
 * last read, the follower reads only the rows since its held tail (the same
 * delta read the open page uses), one or two sessions at a time.
 *
 * Load, measured on the heaviest dogfood tenant (2026-12-10, every session
 * since Nov 1): at most 18 listed sessions were active in any 5 minutes, the
 * busiest minute produced 100 transcript writes across all of them (1.8 MB of
 * full rows), and the busiest hour 8.8 MB. Delta reads are capped at one per
 * session per FOLLOW_MIN_GAP_MS, so the worst minute costs at most ~100 small
 * reads. FOLLOW_COUNT bounds memory (about 200 rows held per session) and the
 * first warm-up, not bandwidth.
 *
 * The listed revision and a page's revision are not always the same number
 * (a stitched thread's pages sum every segment's revision; its listed row
 * reports the head's), so the follower never compares them: it remembers the
 * listed revision it last read at and reads again when that one moves.
 */

/** How many listed sessions are followed, in list order. */
export const FOLLOW_COUNT = 20;
/** At most this many reads in flight at once. */
export const FOLLOW_CONCURRENCY = 2;
/** At most one read per session per this window; a busy turn's writes coalesce into it. */
export const FOLLOW_MIN_GAP_MS = 1_000;
/** A failed read backs off from FOLLOW_MIN_GAP_MS doubling up to this. */
const FOLLOW_MAX_BACKOFF_MS = 30_000;
/** The session page's first page: the follower must hold the same cache entries the page reads. */
export const FOLLOW_PAGE = { limit: 200, branch_mode: "head" } as const;

type ProjectionPages = InfiniteData<AgentSessionProjectionResponse>;

type IdleHandle = number;
const requestIdle: (callback: () => void) => IdleHandle =
  typeof window !== "undefined" && "requestIdleCallback" in window
    ? (callback) => window.requestIdleCallback(callback, { timeout: 1_000 })
    : (callback) => window.setTimeout(callback, 50);
const cancelIdle: (handle: IdleHandle) => void =
  typeof window !== "undefined" && "cancelIdleCallback" in window
    ? (handle) => window.cancelIdleCallback(handle)
    : (handle) => window.clearTimeout(handle);

type NetworkInformationLike = { saveData?: boolean; effectiveType?: string };

/** Data Saver or a 2G-class link: leave the bandwidth to what the user is
 * looking at (session-view-terminal-parity C6). */
export function followAllowed(nav: Navigator | undefined = globalThis.navigator): boolean {
  const connection = (nav as (Navigator & { connection?: NetworkInformationLike }) | undefined)
    ?.connection;
  if (!connection) return true;
  if (connection.saveData) return false;
  return !["slow-2g", "2g"].includes(connection.effectiveType ?? "");
}

function pagesKey(sessionId: string) {
  return agentSessionProjectionPagesOptions(sessionId, FOLLOW_PAGE).queryKey;
}

/** The transcript revision the session lists report for a session; null when no list carries one. */
export function listedTranscriptRevision(queryClient: QueryClient, sessionId: string): number | null {
  let revision: number | null = null;
  for (const [, data] of queryClient.getQueriesData<TimelineSessionsListResponse>({
    queryKey: ["agent-sessions"],
  })) {
    const card = data?.sessions?.find((candidate) => candidate.head.id === sessionId);
    const value = card?.head.session_state?.transcript?.transcript_revision;
    if (typeof value === "number" && Number.isFinite(value)) {
      revision = revision === null ? value : Math.max(revision, value);
    }
  }
  return revision;
}

type Registration = { ids: readonly string[]; activeSessionId: string | null };

export class SessionFollower {
  private readonly registrations = new Map<symbol, Registration>();
  private followed: string[] = [];
  private open = new Set<string>();
  private running = false;
  /** The listed revision when a session's last read started (null: none listed then). */
  private readonly readAt = new Map<string, number | null>();
  private readonly inFlight = new Set<string>();
  private readonly lastStart = new Map<string, number>();
  private readonly failures = new Map<string, number>();
  private readonly pins = new Map<string, () => void>();
  private pumpHandle: IdleHandle | null = null;
  private wakeTimer: number | null = null;
  private unsubscribeCache: (() => void) | null = null;

  constructor(private readonly queryClient: QueryClient) {}

  register(token: symbol, ids: readonly string[], activeSessionId: string | null): void {
    this.registrations.set(token, { ids, activeSessionId });
    this.recompute();
  }

  unregister(token: symbol): void {
    this.registrations.delete(token);
    this.recompute();
  }

  /** Hidden tab, Data Saver: hold what is cached, read nothing. */
  setRunning(running: boolean): void {
    if (this.running === running) return;
    this.running = running;
    if (running) this.requestPump();
    else this.cancelPump();
  }

  private recompute(): void {
    const ordered: string[] = [];
    const seen = new Set<string>();
    const open = new Set<string>();
    for (const { ids, activeSessionId } of this.registrations.values()) {
      if (activeSessionId) open.add(activeSessionId);
      for (const id of ids) {
        if (id && !seen.has(id)) {
          seen.add(id);
          ordered.push(id);
        }
      }
    }
    // A session that was open moved while its page followed it: read once
    // more after it closes so the follower knows where it is.
    for (const id of this.open) if (!open.has(id)) this.readAt.delete(id);
    this.open = open;
    this.followed = ordered.slice(0, FOLLOW_COUNT);
    const followed = new Set(this.followed);
    for (const [id, release] of this.pins) {
      if (!followed.has(id)) {
        release();
        this.pins.delete(id);
        this.readAt.delete(id);
        this.failures.delete(id);
        this.lastStart.delete(id);
      }
    }
    if (this.registrations.size === 0) {
      this.unsubscribeCache?.();
      this.unsubscribeCache = null;
      this.cancelPump();
      return;
    }
    this.unsubscribeCache ??= this.queryClient.getQueryCache().subscribe((event) => {
      // A list frame moved a listed revision (or added a row): look again.
      if (event.type === "updated" && event.query.queryKey[0] === "agent-sessions") this.requestPump();
    });
    this.requestPump();
  }

  private holdsPages(sessionId: string): boolean {
    return (this.queryClient.getQueryData<ProjectionPages>(pagesKey(sessionId))?.pages.length ?? 0) > 0;
  }

  private due(sessionId: string): boolean {
    if (this.open.has(sessionId) || this.inFlight.has(sessionId)) return false;
    // Never read here (or the last read failed). A session with no
    // transcript yet holds no pages after its read, and is not due again
    // until its listed revision moves.
    if (!this.readAt.has(sessionId)) return true;
    const listed = listedTranscriptRevision(this.queryClient, sessionId);
    const last = this.readAt.get(sessionId);
    return listed !== null && (last == null || listed > last);
  }

  private gapFor(sessionId: string): number {
    const failures = this.failures.get(sessionId) ?? 0;
    return Math.min(FOLLOW_MIN_GAP_MS * 2 ** failures, FOLLOW_MAX_BACKOFF_MS);
  }

  private requestPump(): void {
    if (!this.running || this.pumpHandle !== null) return;
    this.pumpHandle = requestIdle(() => {
      this.pumpHandle = null;
      this.pump();
    });
  }

  private cancelPump(): void {
    if (this.pumpHandle !== null) cancelIdle(this.pumpHandle);
    this.pumpHandle = null;
    if (this.wakeTimer !== null) window.clearTimeout(this.wakeTimer);
    this.wakeTimer = null;
  }

  private pump(): void {
    if (!this.running) return;
    const now = Date.now();
    let soonest: number | null = null;
    for (const sessionId of this.followed) {
      if (this.inFlight.size >= FOLLOW_CONCURRENCY) return;
      if (!this.due(sessionId)) continue;
      const wait = (this.lastStart.get(sessionId) ?? -Infinity) + this.gapFor(sessionId) - now;
      if (wait > 0) {
        soonest = soonest === null ? wait : Math.min(soonest, wait);
        continue;
      }
      this.start(sessionId);
    }
    if (soonest !== null && this.wakeTimer === null) {
      this.wakeTimer = window.setTimeout(() => {
        this.wakeTimer = null;
        this.requestPump();
      }, soonest);
    }
  }

  private start(sessionId: string): void {
    this.inFlight.add(sessionId);
    this.lastStart.set(sessionId, Date.now());
    // Read at start: anything listed later is newer than what this read can miss.
    this.readAt.set(sessionId, listedTranscriptRevision(this.queryClient, sessionId));
    const read = this.holdsPages(sessionId)
      ? refreshAgentSessionProjectionTail(this.queryClient, sessionId)
      : this.warm(sessionId);
    void read
      .catch(() => false)
      .then((ok) => {
        this.inFlight.delete(sessionId);
        if (ok) {
          this.failures.delete(sessionId);
        } else {
          this.failures.set(sessionId, (this.failures.get(sessionId) ?? 0) + 1);
          this.readAt.delete(sessionId);
        }
        if (this.followed.includes(sessionId)) this.pin(sessionId);
        this.requestPump();
      });
  }

  /** First read of a session nothing holds: the page's own first read, seeding its pages as the page would. */
  private async warm(sessionId: string): Promise<boolean> {
    const workspace = await this.queryClient.fetchQuery(
      agentSessionWorkspaceQueryOptions(sessionId, FOLLOW_PAGE),
    );
    if (!this.holdsPages(sessionId) && workspace.projection) {
      this.queryClient.setQueryData<ProjectionPages>(pagesKey(sessionId), {
        pages: [workspace.projection],
        pageParams: [{ anchor: "tail" }],
      });
    }
    return true;
  }

  /**
   * Observe a followed session's cache entries so they outlive the cache's
   * idle expiry: a write does not restart it, and a dropped entry would send
   * the next switch back to a stale disk copy. Nothing is fetched by these.
   */
  private pin(sessionId: string): void {
    if (this.pins.has(sessionId) || !this.holdsPages(sessionId)) return;
    const pages = new InfiniteQueryObserver(this.queryClient, {
      ...agentSessionProjectionPagesOptions(sessionId, FOLLOW_PAGE),
      enabled: false,
    });
    const workspace = new QueryObserver(this.queryClient, {
      ...agentSessionWorkspaceQueryOptions(sessionId, FOLLOW_PAGE),
      enabled: false,
    });
    const releasePages = pages.subscribe(() => {});
    const releaseWorkspace = workspace.subscribe(() => {});
    this.pins.set(sessionId, () => {
      releasePages();
      releaseWorkspace();
    });
  }
}

const followers = new WeakMap<QueryClient, SessionFollower>();

export function sessionFollower(queryClient: QueryClient): SessionFollower {
  let follower = followers.get(queryClient);
  if (!follower) {
    follower = new SessionFollower(queryClient);
    followers.set(queryClient, follower);
  }
  return follower;
}
