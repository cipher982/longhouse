import { QueryClient } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { AgentSessionProjectionItem } from "@/shared/api/agents";
import type { TranscriptAnswer, TranscriptAsk } from "../window";

const fetchSessionTranscript = vi.hoisted(() => vi.fn());
vi.mock("@/shared/api/agents", () => ({ fetchSessionTranscript }));
import { closeTranscripts, followTranscript, heldTranscript, holdTranscript, syncTranscript, transcriptQuery } from "../sync";

/**
 * A server with one changing transcript, answering as the Runtime Host does:
 * the whole window as it reads now, held rows named by their place in `have`.
 */
class Server {
  rows: { id: number; version: number }[] = [];
  private nextId = 0;
  hash = (row: { id: number; version: number }) => `${row.id}.${row.version}`.padEnd(8, "_");
  item = (row: { id: number; version: number }) =>
    ({ kind: "event", event: { id: row.id, cursor: `c-${row.id}`, version: row.version } }) as unknown as AgentSessionProjectionItem;
  append(count = 1) {
    for (let n = 0; n < count; n += 1) this.rows.push({ id: (this.nextId += 1), version: 0 });
  }
  window(from: number): string[] {
    return this.rows.slice(from).map(this.hash);
  }
  answer(ask: TranscriptAsk): TranscriptAnswer {
    let from = ask.start === undefined ? -1 : this.rows.findIndex((row) => `c-${row.id}` === ask.start);
    if (ask.start !== undefined && from < 0) from = 0;
    if (from < 0) from = Math.max(0, this.rows.length - (ask.limit ?? 5));
    else if (ask.limit !== undefined) from = Math.max(from, this.rows.length - ask.limit);
    from = Math.max(0, from - (ask.extend ?? 0));
    const have = ask.have?.match(/.{8}/g) ?? [];
    const rows: TranscriptAnswer["rows"] = this.rows.slice(from).map((row) => {
      const at = have.indexOf(this.hash(row));
      return at < 0 ? { hash: this.hash(row), item: this.item(row) } : { keep: [at, 1] };
    });
    return {
      session_id: "s", rows, start: this.rows[from] ? `c-${this.rows[from].id}` : null, has_older: from > 0,
      total: this.rows.length, abandoned_events: 0, transcript_revision: 1,
    };
  }
}

const shown = (client: QueryClient) => heldTranscript(client, "s")?.rows.map((row) => row.hash);

describe("transcript sync", () => {
  beforeEach(() => void vi.useFakeTimers());
  afterEach(() => {
    vi.useRealTimers();
    fetchSessionTranscript.mockReset();
  });

  it("ends equal to the server whatever happened on the way", async () => {
    for (let seed = 1; seed <= 200; seed += 1) {
      let state = seed * 2654435761;
      const roll = (n: number) => ((state = (Math.imul(state ^ (state >>> 15), 2246822507) + 0x9e3779b9) >>> 0) >>> 8) % n;
      const server = new Server();
      server.append(roll(12));
      const client = new QueryClient();
      // An answer is what the server read when the ask arrived, delivered late or never.
      fetchSessionTranscript.mockImplementation(async (_id: string, ask: TranscriptAsk) => {
        await new Promise((done) => setTimeout(done, roll(400)));
        const answer = server.answer(ask);
        await new Promise((done) => setTimeout(done, roll(400)));
        if (roll(5) === 0) throw new Error("dropped");
        return answer;
      });
      const follower = followTranscript(client, "s");
      const disk = roll(2) ? undefined : { ...heldFrom(server), saved: true as const };
      follower.changed();
      for (let step = 0; step < 25; step += 1) {
        switch (roll(8)) {
          case 0: server.append(1 + roll(3)); follower.changed(); break;
          case 1: if (server.rows.length) { server.rows[roll(server.rows.length)].version += 1; follower.changed(); } break;
          case 2: if (server.rows.length) { server.rows.splice(roll(server.rows.length), 1); follower.changed(); } break;
          case 3: if (server.rows.length > 1) { server.rows.push(server.rows.shift()!); follower.changed(); } break;
          case 4: void syncTranscript(client, "s", "head", { extend: 1 + roll(4) }).catch(() => undefined); break;
          case 5: if (disk) holdTranscript(client, "s", "head", disk); follower.changed(); break;
          default: await vi.advanceTimersByTimeAsync(roll(500));
        }
      }
      await vi.advanceTimersByTimeAsync(120_000);
      const rows = shown(client)!;
      expect(rows, `seed ${seed}`).toEqual(server.window(server.rows.length - rows.length));
      const window = heldTranscript(client, "s")!;
      expect(window.hasOlder, `seed ${seed}`).toBe(rows.length < server.rows.length);
      expect(window.saved).toBeUndefined();
      follower.stop();
      client.clear();
    }

    function heldFrom(server: Server) {
      const answer = server.answer({});
      return {
        sessionId: "s", rows: answer.rows as { hash: string; item: AgentSessionProjectionItem }[], start: answer.start ?? null,
        hasOlder: answer.has_older, total: 0, abandonedEvents: 0, revision: 0, expanded: false,
      };
    }
  }, 60_000);

  it("runs one ask at a time, and covers every change with one that started after it", async () => {
    const server = new Server();
    server.append(3);
    let running = 0;
    let most = 0;
    fetchSessionTranscript.mockImplementation(async (_id: string, ask: TranscriptAsk) => {
      most = Math.max(most, (running += 1));
      const answer = server.answer(ask);
      await new Promise((done) => setTimeout(done, 300));
      running -= 1;
      return answer;
    });
    const client = new QueryClient();
    const follower = followTranscript(client, "s");
    const covered: boolean[] = [];
    for (let n = 0; n < 10; n += 1) {
      server.append();
      const newest = server.hash(server.rows.at(-1)!);
      follower.changed({ shown: () => covered.push(shown(client)!.includes(newest)) });
      await vi.advanceTimersByTimeAsync(10);
    }
    await vi.advanceTimersByTimeAsync(5_000);
    expect(most).toBe(1);
    expect(fetchSessionTranscript).toHaveBeenCalledTimes(2);
    expect(covered).toEqual(Array(10).fill(true));
    follower.stop();
  });

  it("keeps the rows through failures and asks until one lands", async () => {
    const server = new Server();
    server.append(3);
    const client = new QueryClient();
    fetchSessionTranscript.mockImplementation(async (_id: string, ask: TranscriptAsk) => server.answer(ask));
    await client.fetchQuery(transcriptQuery(client, "s"));
    fetchSessionTranscript.mockRejectedValue(new Error("503"));
    server.append();
    const follower = followTranscript(client, "s");
    follower.changed();
    await vi.advanceTimersByTimeAsync(20_000);
    expect(shown(client)).toEqual(server.window(0).slice(0, 3));
    fetchSessionTranscript.mockImplementation(async (_id: string, ask: TranscriptAsk) => server.answer(ask));
    await vi.advanceTimersByTimeAsync(16_000);
    expect(shown(client)).toEqual(server.window(0));
    follower.stop();
  });

  it("asks again when an answer is from before a revision already reported", async () => {
    const server = new Server();
    server.append(3);
    let revision = 10;
    const client = new QueryClient();
    fetchSessionTranscript.mockImplementation(async (_id: string, ask: TranscriptAsk) => ({ ...server.answer(ask), transcript_revision: revision }));
    const follower = followTranscript(client, "s");
    follower.changed();
    await vi.advanceTimersByTimeAsync(1_000);
    // The turn's last reply is reported, but reads fail for a while and then
    // still land behind it. Nothing else will change.
    const seen = vi.fn();
    const answer = fetchSessionTranscript.getMockImplementation()!;
    fetchSessionTranscript.mockRejectedValue(new Error("503"));
    follower.changed({ revision: 11, shown: seen });
    await vi.advanceTimersByTimeAsync(90_000);
    fetchSessionTranscript.mockImplementation(answer);
    await vi.advanceTimersByTimeAsync(15_100);
    expect(seen).not.toHaveBeenCalled();
    server.append();
    revision = 11;
    await vi.advanceTimersByTimeAsync(3_000);
    expect(shown(client)).toEqual(server.window(0));
    expect(seen).toHaveBeenCalledTimes(1);
    // A revision no read ever reaches is let go of.
    follower.changed({ revision: 99, shown: seen });
    await vi.advanceTimersByTimeAsync(120_000);
    expect(seen).toHaveBeenCalledTimes(2);
    const asks = fetchSessionTranscript.mock.calls.length;
    await vi.advanceTimersByTimeAsync(120_000);
    expect(fetchSessionTranscript).toHaveBeenCalledTimes(asks);
    follower.stop();
  });

  it("answers a mounting page's query and follower with one ask", async () => {
    const server = new Server();
    server.append(3);
    fetchSessionTranscript.mockImplementation(async (_id: string, ask: TranscriptAsk) => server.answer(ask));
    const client = new QueryClient();
    const opening = client.fetchQuery(transcriptQuery(client, "s"));
    const follower = followTranscript(client, "s");
    follower.changed();
    await opening;
    await vi.advanceTimersByTimeAsync(1_000);
    expect(fetchSessionTranscript).toHaveBeenCalledTimes(1);
    follower.stop();
  });

  it("confirms a disk copy that landed while the opening read was failing", async () => {
    const server = new Server();
    server.append(3);
    const client = new QueryClient();
    fetchSessionTranscript.mockRejectedValue(new Error("503"));
    const opening = client.fetchQuery(transcriptQuery(client, "s")).catch(() => undefined);
    const follower = followTranscript(client, "s");
    follower.changed();
    const { rows, start } = server.answer({});
    holdTranscript(client, "s", "head", {
      sessionId: "s", rows: rows as { hash: string; item: AgentSessionProjectionItem }[], start: start ?? null,
      hasOlder: false, total: 3, abandonedEvents: 0, revision: 1, expanded: false, saved: true,
    });
    await opening;
    fetchSessionTranscript.mockImplementation(async (_id: string, ask: TranscriptAsk) => server.answer(ask));
    await vi.advanceTimersByTimeAsync(5_000);
    expect(heldTranscript(client, "s")?.saved).toBeUndefined();
    follower.stop();
  });

  it("drops an answer that arrives after sign-out, and whatever waited behind it", async () => {
    const server = new Server();
    server.append(3);
    const client = new QueryClient();
    let answered!: () => void;
    fetchSessionTranscript.mockImplementationOnce(async (_id: string, ask: TranscriptAsk) => {
      await new Promise<void>((done) => (answered = done));
      return server.answer(ask);
    });
    const reading = syncTranscript(client, "s");
    await vi.advanceTimersByTimeAsync(1);
    const waiting = syncTranscript(client, "s");
    closeTranscripts(client);
    client.clear();
    answered();
    await expect(reading).rejects.toThrow("signed out");
    void vi.advanceTimersByTimeAsync(1_000);
    await expect(waiting).rejects.toThrow("signed out");
    expect(heldTranscript(client, "s")).toBeUndefined();
    expect(fetchSessionTranscript).toHaveBeenCalledTimes(1);
  });
});
