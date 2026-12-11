/**
 * A session's transcript as the client holds it: one contiguous window of
 * stored rows, from some row to the head, at one revision
 * (control-plane/docs/specs/transcript-replica.md, contract 8).
 *
 * Every function here is pure. The server's rows are stored facts, so a change
 * set names every row a commit changed and applying it needs no knowledge of
 * what else the client holds: no joins, no overlap re-reads, no corrective
 * reads. Anything the replica cannot apply exactly is answered by one read
 * (`/changes?since=`) or a fresh tail.
 */

/** One stored row. `order` sorts rows: plain string comparison, assigned by the server. */
export interface TranscriptRow<Body = unknown> {
  id: string;
  order: string;
  /** The catalog commit that wrote this version of the row. */
  version: number;
  /** A row that is no longer shown keeps its id and order and is hidden. */
  hidden?: boolean;
  body: Body;
}

/** What one or more commits changed, from `base_revision` to `revision`. */
export interface ChangeSet<Body = unknown> {
  base_revision: number;
  revision: number;
  rows: TranscriptRow<Body>[];
  /** Too much changed to send: read a fresh tail instead. */
  reset?: boolean;
}

/** A window read: the newest rows (a tail) or the rows before a cursor (older). */
export interface WindowRead<Body = unknown> {
  revision: number;
  /** Oldest first. */
  rows: TranscriptRow<Body>[];
  /** Older rows exist before the first row of this read. */
  has_older: boolean;
}

export interface Replica<Body = unknown> {
  revision: number;
  /** Oldest first, sorted by `order`, hidden rows included (they keep their place for later versions). */
  rows: TranscriptRow<Body>[];
  /**
   * Where the window starts (`windowKey` of its first row when it was read),
   * or null when the window is the whole log. Every row at or after it is
   * held; none before it is. Kept apart from `rows[0]` because rows move: a
   * rebuild can renumber the first row itself.
   */
  from: string | null;
}

export type ApplyOutcome<Body = unknown> =
  | { kind: "applied"; replica: Replica<Body> }
  /** At or below what is held: nothing to do. */
  | { kind: "stale" }
  /** Follows a revision the replica does not hold: read `/changes?since=replica.revision`. */
  | { kind: "gap" }
  /** The server asked for a fresh tail. */
  | { kind: "reset" };

const byOrder = (a: { order: string; id: string }, b: { order: string; id: string }) =>
  a.order < b.order ? -1 : a.order > b.order ? 1 : a.id < b.id ? -1 : a.id > b.id ? 1 : 0;

/** A row's place: its order, then its id for rows that share an order. Compares as a plain string. */
export const windowKey = (row: { order: string; id: string }) => `${row.order}\u0000${row.id}`;

const inWindow = (from: string | null, row: { order: string; id: string }) => from === null || windowKey(row) >= from;

/** Older rows exist that the replica does not hold. */
export const hasOlder = (replica: Replica<unknown>) => replica.from !== null;

/** A replica from a tail read: the only way a replica starts, besides a disk copy. */
export function replicaFromTail<Body>(read: WindowRead<Body>): Replica<Body> {
  const rows = [...read.rows].sort(byOrder);
  return { revision: read.revision, rows, from: read.has_older && rows[0] ? windowKey(rows[0]) : null };
}

/**
 * Upserts rows by id, at their current place. A row now before the window's
 * start is dropped (held or not): the window stays contiguous, and the reader
 * reads it fresh when paging up. A row now inside the window is held, so rows
 * a rebuild moves in or out are handled like any other change.
 */
function upsert<Body>(replica: Replica<Body>, rows: TranscriptRow<Body>[]): TranscriptRow<Body>[] {
  const byId = new Map(replica.rows.map((row) => [row.id, row]));
  for (const row of rows) {
    const held = byId.get(row.id);
    if (held && held.version >= row.version) continue;
    if (inWindow(replica.from, row)) byId.set(row.id, row);
    else byId.delete(row.id);
  }
  return [...byId.values()].sort(byOrder);
}

/** Contract 8: apply a change set if it continues exactly what is held. */
export function applyChangeSet<Body>(replica: Replica<Body>, change: ChangeSet<Body>): ApplyOutcome<Body> {
  if (change.reset) return { kind: "reset" };
  if (change.revision <= replica.revision) return { kind: "stale" };
  if (change.base_revision !== replica.revision) return { kind: "gap" };
  return applied(replica, change);
}

/**
 * A window that older rows exist before must hold at least one row: if every
 * held row moved out, the reader would see an empty transcript of a session
 * that has rows. Read a fresh tail instead.
 */
function applied<Body>(replica: Replica<Body>, change: ChangeSet<Body>): ApplyOutcome<Body> {
  const rows = upsert(replica, change.rows);
  if (rows.length === 0 && replica.from !== null) return { kind: "reset" };
  return { kind: "applied", replica: { revision: change.revision, rows, from: replica.from } };
}

/**
 * The answer to `/changes?since=replica.revision`: every row version after
 * it. Same as a change set, except a reply can only be stale, never a gap.
 */
export function applyChangesSince<Body>(replica: Replica<Body>, change: ChangeSet<Body>): ApplyOutcome<Body> {
  if (change.reset) return { kind: "reset" };
  if (change.base_revision > replica.revision) return { kind: "gap" };
  if (change.revision <= replica.revision) return { kind: "stale" };
  return applied(replica, change);
}

/**
 * Prepends an older window read before the first held row. Row versions merge
 * by the higher version, so arrival order never matters for one row. The read
 * vouches for its rows only up to its own revision, so the replica's revision
 * drops to the lower of the two: the next sync asks for what changed since
 * then, and those versions are applied like any others. Lowering a revision
 * is always safe; claiming one the rows do not have is how a copy strands.
 */
export function prependOlder<Body>(replica: Replica<Body>, read: WindowRead<Body>): Replica<Body> {
  const first = read.rows[0];
  const from = read.has_older && first ? windowKey(first) : null;
  const byId = new Map(replica.rows.map((row) => [row.id, row]));
  for (const row of read.rows) {
    const held = byId.get(row.id);
    if (!held || held.version < row.version) byId.set(row.id, row);
  }
  return {
    revision: Math.min(replica.revision, read.revision),
    rows: [...byId.values()].filter((row) => inWindow(from, row)).sort(byOrder),
    from,
  };
}

/** The rows to show, oldest first. */
export function visibleRows<Body>(replica: Replica<Body>): TranscriptRow<Body>[] {
  return replica.rows.filter((row) => !row.hidden);
}

/** A replica as stored on disk is a replica: validate its shape, nothing more. */
export function replicaFromDisk<Body>(value: unknown): Replica<Body> | null {
  if (!value || typeof value !== "object") return null;
  const candidate = value as Partial<Replica<Body>>;
  if (typeof candidate.revision !== "number" || !Number.isFinite(candidate.revision)) return null;
  if (!Array.isArray(candidate.rows) || !(candidate.from === null || typeof candidate.from === "string")) return null;
  return { revision: candidate.revision, rows: [...candidate.rows].sort(byOrder), from: candidate.from };
}
