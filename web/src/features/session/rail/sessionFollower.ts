import { QueryObserver, type QueryClient } from "@tanstack/react-query";
import { agentSessionWorkspaceQueryOptions } from "@/shared/api/useAgentSessions";
import type { TimelineSessionsListResponse } from "@/shared/api/agents";
import { heldTranscript, syncTranscript, transcriptQuery } from "@/shared/transcript/sync";

/**
 * Keeps the transcripts of the listed sessions current while they are not
 * open, so switching to one paints what the session looks like now instead
 * of what it looked like when it was last open.
 *
 * The session lists (rail, Timeline) already follow every session over their
 * own stream, and each listed row carries the session's transcript revision.
 * When a followed session's listed revision moves past the one seen at its
 * last read, the follower asks for its transcript window (the same ask the
 * open page makes, answered with only what changed) and reads the session
 * header, one or two sessions at a time.
 *
 * Load, measured on the heaviest dogfood tenant (2026-12-10, every session
 * since Nov 1): at most 18 listed sessions were active in any 5 minutes, the
 * busiest minute produced 100 transcript writes across all of them (1.8 MB of
 * full rows), and the busiest hour 8.8 MB. Reads are capped at one per
 * session per FOLLOW_MIN_GAP_MS, so the worst minute costs at most ~100 small
 * answers and as many header reads. FOLLOW_COUNT bounds memory (200 rows
 * per session, more for one the reader scrolled up through while it was open)
 * and the first warm-up (one 200-row read per session), not bandwidth.
 *
 * The listed revision and a page's revision are not always the same number
 * (a stitched thread's pages sum every segment's revision; its listed row
 * reports the head's), so the follower never compares them: it remembers the
 * listed revision it last read at and reads again when that one moves.
 */

/** How many listed sessions are followed, in list order. */
export const FOLLOW_COUNT = 20;
/** At most this many sessions read at once (each a delta read and a header read). */
export const FOLLOW_CONCURRENCY = 2;
/** At most one read per session per this window; a busy turn's writes coalesce into it. */
export const FOLLOW_MIN_GAP_MS = 1_000;
/** A failed read backs off from FOLLOW_MIN_GAP_MS doubling up to this. */
const FOLLOW_MAX_BACKOFF_MS = 30_000;
/**
 * How long what is followed stays held after the last list unmounts. A route
 * change (Timeline to a session) or the compact rail opening unmounts one list
 * before the next mounts; without this the next one would read every session
 * again.
 */
const FOLLOW_RELEASE_GRACE_MS = 5_000;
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
 * looking at. */
export function followAllowed(nav: Navigator | undefined = globalThis.navigator): boolean {
  const connection = (nav as (Navigator & { connection?: NetworkInformationLike }) | undefined)
    ?.connection;
  if (!connection) return true;
  if (connection.saveData) return false;
  return !["slow-2g", "2g"].includes(connection.effectiveType ?? "");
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
  private readonly inFlight = new Map<string, number | null>();
  private readonly lastStart = new Map<string, number>();
  private readonly failures = new Map<string, number>();
  private readonly pins = new Map<string, () => void>();
  private pumpHandle: IdleHandle | null = null;
  private wakeTimer: number | null = null;
  private wakeAt = 0;
  private releaseTimer: number | null = null;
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
    // The open session is its page's to follow, and does not take a place.
    const followedIds = ordered.filter((id) => !open.has(id)).slice(0, FOLLOW_COUNT);
    // No list, or one still loading (the rail lists only the open session
    // until its list arrives): hold what is followed for a moment instead of
    // dropping it, so the list that arrives next finds it held.
    if (followedIds.length === 0) {
      this.trackOpen(open);
      this.unsubscribeCache?.();
      this.unsubscribeCache = null;
      this.cancelPump();
      if (this.releaseTimer === null) {
        this.releaseTimer = window.setTimeout(() => {
          this.releaseTimer = null;
          if (!this.following()) this.follow([], new Set());
        }, FOLLOW_RELEASE_GRACE_MS);
      }
      return;
    }
    if (this.releaseTimer !== null) window.clearTimeout(this.releaseTimer);
    this.releaseTimer = null;
    this.follow(followedIds, open);
    this.unsubscribeCache ??= this.queryClient.getQueryCache().subscribe((event) => {
      // A list frame moved a listed revision (or added a row): look again.
      if (event.type === "updated" && event.query.queryKey[0] === "agent-sessions") this.requestPump();
    });
    this.requestPump();
  }

  /** Whether any registered list has a session to follow besides the open one. */
  private following(): boolean {
    const open = new Set<string>();
    for (const { activeSessionId } of this.registrations.values()) if (activeSessionId) open.add(activeSessionId);
    for (const { ids } of this.registrations.values()) if (ids.some((id) => id && !open.has(id))) return true;
    return false;
  }

  private follow(followedIds: string[], open: Set<string>): void {
    this.trackOpen(open);
    this.followed = followedIds;
    const followed = new Set(followedIds);
    for (const [id, release] of this.pins) {
      if (followed.has(id)) continue;
      release();
      this.pins.delete(id);
    }
    for (const entries of [this.readAt, this.failures, this.lastStart]) {
      for (const id of [...entries.keys()]) if (!followed.has(id)) entries.delete(id);
    }
    // A session that was open had its pin released to its page; hold it again.
    for (const id of followedIds) this.pin(id);
  }

  private trackOpen(open: Set<string>): void {
    // A session that just closed was kept current by its page: when what it
    // holds reached the listed revision it stands there, and is read again
    // only when that moves. Closed mid-update (or still on a disk copy), it
    // is read now.
    for (const id of this.open) {
      if (open.has(id)) continue;
      const listed = listedTranscriptRevision(this.queryClient, id);
      if (this.holds(id) && this.reached(id, listed)) this.readAt.set(id, listed);
      else this.readAt.delete(id);
    }
    this.open = open;
  }

  private holds(sessionId: string): boolean {
    return heldTranscript(this.queryClient, sessionId) !== undefined;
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
    // No list mounted (inside the release grace): hold, read nothing more.
    if (!this.running || this.followed.length === 0 || this.releaseTimer !== null || this.pumpHandle !== null) return;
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

  /** Wake for the soonest session still inside its gap; an earlier one replaces a later wake. */
  private wakeIn(ms: number): void {
    const at = Date.now() + ms;
    if (this.wakeTimer !== null && at >= this.wakeAt) return;
    if (this.wakeTimer !== null) window.clearTimeout(this.wakeTimer);
    this.wakeAt = at;
    this.wakeTimer = window.setTimeout(() => {
      this.wakeTimer = null;
      this.requestPump();
    }, ms);
  }

  private pump(): void {
    if (!this.running || this.releaseTimer !== null) return;
    const now = Date.now();
    let soonest: number | null = null;
    // On a slow link the first two sessions can change again before either
    // read finishes. Give the least recently served session the next slot.
    // Stable ties preserve rail order for the initial warm-up.
    const ordered = [...this.followed].sort(
      (a, b) => (this.lastStart.get(a) ?? 0) - (this.lastStart.get(b) ?? 0),
    );
    for (const sessionId of ordered) {
      if (this.inFlight.size >= FOLLOW_CONCURRENCY) return;
      if (!this.due(sessionId)) continue;
      const wait = (this.lastStart.get(sessionId) ?? -Infinity) + this.gapFor(sessionId) - now;
      if (wait > 0) {
        soonest = soonest === null ? wait : Math.min(soonest, wait);
        continue;
      }
      this.start(sessionId);
    }
    if (soonest !== null) this.wakeIn(soonest);
  }

  private start(sessionId: string): void {
    this.lastStart.set(sessionId, Date.now());
    // Read at start: anything listed later is newer than what this read can miss.
    const listed = listedTranscriptRevision(this.queryClient, sessionId);
    this.inFlight.set(sessionId, listed);
    this.readAt.set(sessionId, listed);
    void this.read(sessionId)
      .then((ok) => ok && this.reached(sessionId, listed))
      .catch(() => false)
      .then((ok) => {
        this.inFlight.delete(sessionId);
        if (!this.followed.includes(sessionId)) {
          this.readAt.delete(sessionId);
          this.failures.delete(sessionId);
          this.lastStart.delete(sessionId);
        } else {
          if (ok) {
            this.failures.delete(sessionId);
          } else {
            this.failures.set(sessionId, (this.failures.get(sessionId) ?? 0) + 1);
            this.readAt.delete(sessionId);
          }
          this.pin(sessionId);
        }
        this.requestPump();
      });
  }

  /**
   * Whether the held transcript reached the revision listed when the read
   * started. A read can succeed and still land on an older snapshot (the
   * catalog not yet caught up); that counts as a failed read, retried with
   * backoff, or the session would paint that snapshot on switch-back and then
   * redraw. A stitched thread's pages sum every segment's revision, so for it
   * this check is always met: it is a guard for the common case, not a proof.
   */
  private reached(sessionId: string, listed: number | null): boolean {
    if (listed === null || !this.holds(sessionId)) return true;
    return (heldTranscript(this.queryClient, sessionId)?.revision ?? -1) >= listed;
  }

  /** Its rows, and its header beside them: a stale status would still change on switch-back. */
  private async read(sessionId: string): Promise<boolean> {
    const [rows, header] = await Promise.allSettled([
      syncTranscript(this.queryClient, sessionId),
      this.queryClient.fetchQuery({ ...agentSessionWorkspaceQueryOptions(sessionId), staleTime: 0 }),
    ]);
    return rows.status === "fulfilled" && header.status === "fulfilled";
  }

  /**
   * Observe a followed session's cache entries so they outlive the cache's
   * idle expiry: a write does not restart it, and a dropped entry would send
   * the next switch back to a stale disk copy. Nothing is fetched by these.
   */
  private pin(sessionId: string): void {
    if (this.pins.has(sessionId) || !this.holds(sessionId)) return;
    const transcript = new QueryObserver(this.queryClient, {
      ...transcriptQuery(this.queryClient, sessionId),
      enabled: false,
    });
    const workspace = new QueryObserver(this.queryClient, {
      ...agentSessionWorkspaceQueryOptions(sessionId),
      enabled: false,
    });
    const releaseTranscript = transcript.subscribe(() => {});
    const releaseWorkspace = workspace.subscribe(() => {});
    this.pins.set(sessionId, () => {
      releaseTranscript();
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
