import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  noteTranscriptCommit,
  noteTranscriptDelta,
  noteTranscriptFallback,
  noteTranscriptWake,
  resetTranscriptLatencyBeacon,
  WAITING_REASON,
} from "../transcriptLatencyBeacon";
import type { SessionWorkspaceStreamChange } from "@/shared/api/agents";

function wake(
  revision: number,
  extra: Partial<SessionWorkspaceStreamChange> = {},
): SessionWorkspaceStreamChange {
  return {
    session_id: "s1",
    change_kind: "ingest",
    latest_event_id: 0,
    thread_session_count: 1,
    server_fanout_at_ms: 1_000,
    server_now_ms: 1_004,
    transcript_revision: revision,
    trace: { p: 5, e: 20, u: 10, s: 60 },
    ...extra,
  };
}

describe("transcriptLatencyBeacon", () => {
  let now = 0;
  const posts: Array<Record<string, unknown>> = [];

  beforeEach(() => {
    resetTranscriptLatencyBeacon();
    posts.length = 0;
    now = 100;
    vi.spyOn(performance, "now").mockImplementation(() => now);
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((callback) => {
      now += 7;
      callback(now);
      return 1;
    });
    vi.spyOn(window, "setTimeout").mockImplementation(((
      callback: () => void,
    ) => {
      now += 3;
      callback();
      return 1;
    }) as unknown as typeof window.setTimeout);
    vi.stubGlobal(
      "fetch",
      vi.fn(async (_url: string, init: RequestInit) => {
        posts.push(JSON.parse(String(init.body)));
        return {
          ok: true,
          headers: new Headers({ "X-Longhouse-Server-Ms": "2" }),
        } as Response;
      }),
    );
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("says a row came with its wake, or why it was read instead", () => {
    noteTranscriptWake("s1", wake(8), 7);
    noteTranscriptDelta("s1", 8, "wake");
    noteTranscriptCommit("s1", 8);
    noteTranscriptWake("s1", wake(9, { rows_skipped: "user_row" }), 8);
    noteTranscriptCommit("s1", 9);
    noteTranscriptWake("s1", wake(10), 9);
    noteTranscriptFallback("s1", 10, "client:tool_start");
    noteTranscriptCommit("s1", 10);
    // Waiting for a missing revision is the reason until a later one replaces it.
    noteTranscriptWake("s1", wake(11), 10);
    noteTranscriptFallback("s1", 11, WAITING_REASON);
    noteTranscriptFallback("s1", 11, "client:gap");
    noteTranscriptCommit("s1", 11);
    noteTranscriptWake("s1", wake(12), 11);
    noteTranscriptFallback("s1", 12, WAITING_REASON);
    noteTranscriptCommit("s1", 12);
    const samples = posts.flatMap((post) => post.samples as Array<Record<string, unknown>>);
    expect(samples.map((sample) => [sample.via, sample.reason])).toEqual([
      ["wake", undefined],
      ["http", "user_row"],
      ["http", "client:tool_start"],
      ["http", "client:gap"],
      ["http", "client:waiting"],
    ]);
  });

  it("times a pushed row from its wake to the paint after the commit that holds it", () => {
    noteTranscriptWake("s1", wake(8), 7);
    now = 140;
    noteTranscriptDelta("s1", 8);
    now = 150;
    noteTranscriptCommit("s1", 7); // an older commit: still waiting
    expect(posts).toHaveLength(0);
    noteTranscriptCommit("s1", 8);
    expect(posts).toHaveLength(1);
    const [sample] = posts[0].samples as Array<Record<string, unknown>>;
    expect(sample).toMatchObject({
      session_id: "s1",
      trace: { p: 5, e: 20, u: 10, s: 60 },
      server_fanout_at_ms: 1_000,
      frame_server_now_ms: 1_004,
      wake_to_delta_ms: 40,
      wake_to_rows_ms: 50,
      commit_to_paint_ms: 10,
      via: "delta",
    });
    expect(posts[0].rtt_ms).toBeNull();
  });

  it("reports the network round trip of its previous post without the server's time", async () => {
    noteTranscriptWake("s1", wake(2), 1);
    noteTranscriptCommit("s1", 2); // posts at now=110, settles at now=130
    now = 130;
    await Promise.resolve();
    await Promise.resolve();
    noteTranscriptWake("s1", wake(3), 2);
    noteTranscriptCommit("s1", 3);
    expect(posts[1].rtt_ms).toBe(130 - 110 - 2);
  });

  it("ignores replayed, untraced and already held wakes", () => {
    noteTranscriptWake("s1", wake(8, { replayed: true }), 7);
    noteTranscriptWake("s1", wake(8, { trace: undefined }), 7);
    noteTranscriptWake("s1", wake(8), 8);
    noteTranscriptCommit("s1", 9);
    expect(posts).toHaveLength(0);
  });

  it("times wake to delta only for rows a pushed delta brought", () => {
    // Review of de1f5b4ea, finding 18: rows applied from the wake itself sent
    // a ~0 ms wake_to_delta, and most live rows come that way, so the
    // client_wake_to_delta histogram stopped measuring pushed deltas.
    noteTranscriptWake("s1", wake(8), 7);
    noteTranscriptDelta("s1", 8, "wake");
    noteTranscriptCommit("s1", 8);
    const [sample] = posts[0].samples as Array<Record<string, unknown>>;
    expect(sample).toMatchObject({ via: "wake", wake_to_delta_ms: null });
  });

  it("keeps every field inside the range the server accepts, so one stall cannot reject the batch", () => {
    noteTranscriptWake("s1", wake(8), 7);
    now = 100 + 700_000;
    noteTranscriptDelta("s1", 8);
    noteTranscriptCommit("s1", 8);
    const [sample] = posts[0].samples as Array<Record<string, unknown>>;
    expect(sample.wake_to_rows_ms).toBe(600_000);
    expect(sample.wake_to_delta_ms).toBeNull();
    expect(sample.via).toBe("delta");
  });

  it("marks a row read over HTTP when no delta came", () => {
    noteTranscriptWake("s1", wake(3), 2);
    now = 2_200;
    noteTranscriptCommit("s1", 3);
    const [sample] = posts[0].samples as Array<Record<string, unknown>>;
    expect(sample).toMatchObject({
      via: "http",
      wake_to_delta_ms: null,
      wake_to_rows_ms: 2_100,
    });
  });
});
