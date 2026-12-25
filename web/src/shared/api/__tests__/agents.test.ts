import { beforeEach, describe, expect, it, vi } from "vitest";

const baseMocks = vi.hoisted(() => ({
  request: vi.fn(),
  buildUrl: vi.fn((path: string) => `/api${path}`),
}));

vi.mock("../base", () => baseMocks);

import {
  createSessionResumeIntent,
  fetchAgentSessions,
  fetchAgentSessionWorkspace,
  fetchSessionTranscript,
  fetchSessionSubagents,
  respondToPauseRequest,
} from "../agents";

describe("query timeline normalization", () => {
  beforeEach(() => {
    baseMocks.request.mockReset();
  });

  it("preserves canonical storage-v2 thread cards instead of grouping them again", async () => {
    const head = {
      id: "head-1",
      session_state: { pending_interaction: null },
    };
    const card = {
      thread_id: "thread-1",
      timeline_anchor_at: "2026-07-20T12:00:00Z",
      head,
      detail: head,
      root: head,
      continuation_count: 1,
      started_origin_label: "laptop",
      head_origin_label: "laptop",
    };
    baseMocks.request.mockResolvedValue({
      sessions: [card],
      total: 1,
      has_real_sessions: true,
      coverage: { indexed_sessions: 8, expected_sessions: 10, complete: false, lagging_sessions: 2 },
    });

    const result = await fetchAgentSessions({ query: "durable storage", limit: 50 });

    expect(result.sessions).toEqual([card]);
    expect(result.sessions[0].head).toBe(head);
    expect(result.query_grouping_mode).toBe("grouped_results");
    expect(result.coverage).toEqual({ indexed_sessions: 8, expected_sessions: 10, complete: false, lagging_sessions: 2 });
  });
});

describe("live session fetches", () => {
  beforeEach(() => {
    baseMocks.request.mockReset();
    baseMocks.request.mockResolvedValue({});
  });

  it("reads the header without rows, past the browser cache", async () => {
    const session = { id: "session-1" };
    baseMocks.request.mockResolvedValue({ session, thread: {} });
    // The thread's copy of the session is not sent twice.
    await expect(fetchAgentSessionWorkspace("session-1")).resolves.toMatchObject({ thread: { sessions: [session] } });

    expect(baseMocks.request).toHaveBeenCalledWith(
      "/timeline/sessions/session-1/workspace?detail=lite&include_projection=false",
      { method: "GET", cache: "no-store", signal: expect.any(AbortSignal) },
    );
  });

  it("asks for the transcript past the browser cache, with a deadline joined to the caller's signal", async () => {
    baseMocks.request.mockResolvedValue({ rows: [] });
    const caller = new AbortController();
    await fetchSessionTranscript("session-1", { start: "c1", have: "aaaaaaaa" }, caller.signal);

    const [path, init] = baseMocks.request.mock.calls[0];
    expect(path).toBe("/timeline/sessions/session-1/transcript");
    expect(init).toMatchObject({ method: "POST", cache: "no-store" });
    expect(JSON.parse(init.body)).toEqual({ start: "c1", have: "aaaaaaaa" });
    expect(init.signal.aborted).toBe(false);
    caller.abort();
    expect(init.signal.aborted).toBe(true);
  });

  it("lets a deadline or session change release a pending worker read", async () => {
    const deadline = new AbortController();
    const timeout = vi.spyOn(AbortSignal, "timeout").mockReturnValue(deadline.signal);
    try {
      const caller = new AbortController();
      await fetchSessionSubagents("session-1", caller.signal);
      const first = baseMocks.request.mock.calls[0][1].signal as AbortSignal;
      caller.abort();
      expect(first.aborted).toBe(true);

      await fetchSessionSubagents("session-1", new AbortController().signal);
      const second = baseMocks.request.mock.calls[1][1].signal as AbortSignal;
      expect(second.aborted).toBe(false);
      deadline.abort();
      expect(second.aborted).toBe(true);
    } finally {
      timeout.mockRestore();
    }
  });

  it("requests a fresh Resume terminal handoff", async () => {
    await createSessionResumeIntent("session-1");

    expect(baseMocks.request).toHaveBeenCalledWith(
      "/timeline/sessions/session-1/resume-intent",
      { method: "POST" },
    );
  });
});

describe("pause request answers", () => {
  beforeEach(() => {
    baseMocks.request.mockReset();
    baseMocks.request.mockResolvedValue({});
  });

  it("posts to the session-chat route the server mounts", async () => {
    await respondToPauseRequest("session-1", "pause-1", { response: "yes" } as never);

    expect(baseMocks.request).toHaveBeenCalledWith(
      "/sessions/session-1/pause-requests/pause-1/response",
      expect.objectContaining({ method: "POST" }),
    );
  });
});
