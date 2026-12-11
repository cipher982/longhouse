/**
 * The acceptance test for contract 8 (transcript-replica.md): whatever the
 * server did and however the frames arrived, one sync leaves the replica equal
 * to the server's log over the replica's window.
 *
 * A model server keeps a log of versioned rows and emits a change set per
 * commit. A model client receives them through a channel that drops,
 * duplicates and reorders, reads tails, older pages and `/changes`, takes
 * reads whose answers arrive late, reconnects, and restarts from a disk copy
 * saved at any moment.
 */
import { describe, expect, it } from "vitest";
import {
  applyChangeSet,
  applyChangesSince,
  prependOlder,
  replicaFromDisk,
  replicaFromTail,
  type ChangeSet,
  type Replica,
  type TranscriptRow,
  type WindowRead,
  windowKey,
} from "../replica";

type Row = TranscriptRow<string>;

function rng(seed: number) {
  let s = seed >>> 0;
  return () => {
    s = (s + 0x6d2b79f5) >>> 0;
    let t = s;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const SEEDS = Number(process.env.REPLICA_SEEDS ?? 3000);
const TAIL = 12;
const PAGE = 8;
const CHANGES_LIMIT = 40;
const FRAME_LIMIT = 25;
const order = (n: number) => String(n).padStart(8, "0");

class Server {
  revision = 0;
  rows = new Map<string, Row>();
  private nextId = 0;
  private nextOrder = 1000;
  constructor(private random: () => number) {}

  private sorted(): Row[] {
    return [...this.rows.values()].sort((a, b) => (windowKey(a) < windowKey(b) ? -1 : 1));
  }

  /** One commit: some appends, some in-place changes, sometimes a rebuild. Returns its change set. */
  commit(): ChangeSet<string> {
    const base = this.revision;
    this.revision += 1 + Math.floor(this.random() * 3);
    const changed = new Map<string, Row>();
    const write = (row: Omit<Row, "version">) => {
      const next = { ...row, version: this.revision };
      this.rows.set(row.id, next);
      changed.set(row.id, next);
    };
    const existing = this.sorted();
    const kind = this.random();
    if (kind < 0.55 || existing.length === 0) {
      const count = 1 + Math.floor(this.random() * 4);
      for (let i = 0; i < count; i += 1) {
        // Mostly appended at the head; sometimes written late, into the past.
        const late = existing.length > 0 && this.random() < 0.1;
        const at = late ? Number(existing[Math.floor(this.random() * existing.length)].order) - 1 : (this.nextOrder += 10);
        write({ id: `r${this.nextId++}`, order: order(at), body: `b${this.revision}` });
      }
    } else if (kind < 0.85) {
      // A tool result finishing a call, a settle pass, a hidden row: anywhere in the log.
      const count = 1 + Math.floor(this.random() * 3);
      for (let i = 0; i < count; i += 1) {
        const row = existing[Math.floor(this.random() * existing.length)];
        write({ id: row.id, order: row.order, body: `b${this.revision}`, hidden: this.random() < 0.2 ? true : row.hidden });
      }
    } else if (kind < 0.93) {
      // A rebuild: many rows get new versions, ids and order kept.
      for (const row of existing) if (this.random() < 0.6) write({ id: row.id, order: row.order, body: `rebuilt${this.revision}` });
    } else {
      // A rebuild that renumbers positions (the Cursor store render): rows keep their ids and move.
      for (const row of existing) {
        if (this.random() < 0.3) {
          const moved = Number(row.order) + Math.floor((this.random() - 0.5) * 200);
          write({ id: row.id, order: order(Math.max(1, moved)), body: `moved${this.revision}`, hidden: row.hidden });
        }
      }
    }
    const rows = [...changed.values()];
    return rows.length > FRAME_LIMIT
      ? { base_revision: base, revision: this.revision, rows: [], reset: true }
      : { base_revision: base, revision: this.revision, rows };
  }

  tail(): WindowRead<string> {
    const all = this.sorted();
    const from = Math.max(0, all.length - TAIL);
    return { revision: this.revision, rows: all.slice(from), has_older: from > 0 };
  }

  olderThanKey(before: string): WindowRead<string> {
    const all = this.sorted().filter((row) => windowKey(row) < before);
    const start = Math.max(0, all.length - PAGE);
    return { revision: this.revision, rows: all.slice(start), has_older: start > 0 };
  }

  changesSince(revision: number): ChangeSet<string> {
    const rows = [...this.rows.values()].filter((row) => row.version > revision);
    return rows.length > CHANGES_LIMIT
      ? { base_revision: revision, revision: this.revision, rows: [], reset: true }
      : { base_revision: revision, revision: this.revision, rows };
  }
}

/** A read the client started; its answer is taken now and applied later. */
type Pending =
  | { kind: "tail"; read: WindowRead<string> }
  | { kind: "since"; change: ChangeSet<string> }
  | { kind: "older"; read: WindowRead<string> };

class Client {
  replica: Replica<string> | null = null;
  disk: unknown = null;
  inbox: ChangeSet<string>[] = [];
  pending: Pending[] = [];
  constructor(private server: Server, private random: () => number) {}

  private readSince() {
    if (this.replica) this.pending.push({ kind: "since", change: this.server.changesSince(this.replica.revision) });
    else this.pending.push({ kind: "tail", read: this.server.tail() });
  }

  private settle(outcome: ReturnType<typeof applyChangeSet<string>>) {
    if (outcome.kind === "applied") this.replica = outcome.replica;
    else if (outcome.kind === "gap") this.readSince();
    else if (outcome.kind === "reset") this.pending.push({ kind: "tail", read: this.server.tail() });
  }

  deliverFrame() {
    const at = Math.floor(this.random() * this.inbox.length);
    const [frame] = this.inbox.splice(this.random() < 0.7 ? 0 : at, 1);
    if (!frame) return;
    if (!this.replica) return this.readSince();
    this.settle(applyChangeSet(this.replica, frame));
  }

  finishRead() {
    const at = this.random() < 0.7 ? 0 : Math.floor(this.random() * this.pending.length);
    const [read] = this.pending.splice(at, 1);
    if (!read) return;
    if (read.kind === "tail") {
      // A tail is the truth for its window: it replaces what is held unless what is held is newer.
      if (!this.replica || read.read.revision >= this.replica.revision) this.replica = replicaFromTail(read.read);
      return;
    }
    if (!this.replica) return;
    if (read.kind === "since") return this.settle(applyChangesSince(this.replica, read.change));
    // Only a read of the rows right above the window, as it stands now, continues it.
    const from = this.replica.from;
    const top = read.read.rows[read.read.rows.length - 1];
    if (from === null || !top || windowKey(top) >= from) return;
    if (this.server.olderThanKey(from).rows.at(-1)?.id !== top.id) return;
    this.replica = prependOlder(this.replica, read.read);
  }

  pageUp() {
    const from = this.replica?.from;
    if (from) this.pending.push({ kind: "older", read: this.server.olderThanKey(from) });
  }

  saveToDisk() {
    this.disk = this.replica ? JSON.parse(JSON.stringify(this.replica)) : null;
  }

  restart() {
    this.inbox = [];
    this.pending = [];
    this.replica = replicaFromDisk<string>(this.disk);
    this.readSince();
  }

  reconnect() {
    this.inbox = [];
    this.readSince();
  }

  /** Quiet network: every frame and read lands, then one `/changes` read. */
  sync() {
    for (let guard = 0; guard < 500 && (this.inbox.length || this.pending.length); guard += 1) {
      if (this.inbox.length) this.deliverFrame();
      else this.finishRead();
    }
    for (let round = 0; round < 5; round += 1) {
      this.readSince();
      while (this.pending.length) this.finishRead();
      if (this.replica?.revision === this.server.revision) break;
    }
  }
}

function expectConverged(server: Server, client: Client, seed: number) {
  const replica = client.replica!;
  expect(replica, `seed ${seed}`).not.toBeNull();
  expect(replica.revision, `seed ${seed}: revision`).toBe(server.revision);
  const all = [...server.rows.values()].sort((a, b) => (windowKey(a) < windowKey(b) ? -1 : 1));
  const window = all.filter((row) => replica.from === null || windowKey(row) >= replica.from);
  expect(replica.rows.map((row) => `${row.id}@${row.version}`), `seed ${seed}: window`).toEqual(
    window.map((row) => `${row.id}@${row.version}`),
  );
  // The window is never empty while the log is not: a reader always sees the newest rows.
  if (all.length > 0) expect(replica.rows.length, `seed ${seed}: empty window`).toBeGreaterThan(0);
}

describe("transcript replica converges", () => {
  it("after any history of commits, lost and reordered frames, late reads, paging and restarts", () => {
    for (let seed = 1; seed <= SEEDS; seed += 1) {
      const random = rng(seed);
      const server = new Server(random);
      const client = new Client(server, random);
      for (let i = 0; i < 3; i += 1) server.commit();
      client.reconnect();
      const steps = 40 + Math.floor(random() * 80);
      for (let step = 0; step < steps; step += 1) {
        const action = random();
        if (action < 0.35) {
          const frame = server.commit();
          const fate = random();
          if (fate < 0.1) continue; // dropped
          client.inbox.push(frame);
          if (fate > 0.95) client.inbox.push(frame); // duplicated
        } else if (action < 0.55) client.deliverFrame();
        else if (action < 0.75) client.finishRead();
        else if (action < 0.85) client.pageUp();
        else if (action < 0.9) client.saveToDisk();
        else if (action < 0.95) client.restart();
        else client.reconnect();
      }
      client.sync();
      expectConverged(server, client, seed);
    }
  }, 120_000);
});
