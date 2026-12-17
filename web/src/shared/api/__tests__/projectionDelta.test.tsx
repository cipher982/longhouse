import { act, renderHook, waitFor } from "@testing-library/react";
import { InfiniteQueryObserver, QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  applyProjectionDelta,
  applyPushedInputRows,
  applyPushedProjectionDelta,
  heldInputsBehind,
  heldInputsMatch,
  heldInputsMayMove,
  heldTranscriptRevision,
  inputsAboveTailUnread,
  markInputsAboveTailStale,
  agentSessionProjectionPagesOptions,
  projectionDeltaAnchor,
  refreshAgentSessionProjectionTail,
  useAgentSessionProjectionInfinite,
  watchScrollBack,
} from "../useAgentSessions";
import type { AgentSessionProjectionResponse } from "../index";
import type { QueuedInputSummary } from "../sessionChat";
import { settleInputItems } from "../projectionInputs";

const apiMocks = vi.hoisted(() => ({
  fetchAgentSessions: vi.fn(),
  fetchAgentSessionProjection: vi.fn(),
  fetchAgentSessionWorkspace: vi.fn(),
  fetchAgentFilters: vi.fn(),
  fetchRecall: vi.fn(),
  fetchRecallContext: vi.fn(),
}));

vi.mock("../index", () => apiMocks);

function page(
  ids: number[],
  {
    generationId = "gen-1",
    hasMore = false,
    nextCursor = null,
    running = [] as number[],
    revision,
  }: {
    generationId?: string;
    hasMore?: boolean;
    nextCursor?: string | null;
    running?: number[];
    revision?: number;
  } = {},
): AgentSessionProjectionResponse {
  return {
    root_session_id: "s",
    focus_session_id: "s",
    head_session_id: "s",
    path_session_ids: ["s"],
    items: ids.map((id) => ({
      kind: "event" as const,
      session_id: "s",
      timestamp: `2026-10-06T12:00:${String(id % 60).padStart(2, "0")}Z`,
      event: {
        id,
        cursor: `c-${id}`,
        role: "assistant",
        content_text: `event ${id}`,
        tool_input_json: null,
        tool_output_text: null,
        tool_call_id: null,
        tool_call_state: running.includes(id) ? ("running" as const) : null,
        timestamp: `2026-10-06T12:00:${String(id % 60).padStart(2, "0")}Z`,
      },
    })),
    total: ids.length,
    generation_id: generationId,
    has_more: hasMore,
    next_cursor: nextCursor,
    ...(revision !== undefined ? { transcript_revision: revision } : {}),
  };
}

const range = (from: number, to: number) => Array.from({ length: to - from + 1 }, (_, i) => from + i);

describe("projectionDeltaAnchor", () => {
  it("re-reads the last twenty rows", () => {
    expect(projectionDeltaAnchor(page(range(1, 25)))).toEqual({ index: 5, cursor: "c-5" });
  });

  it("starts before an older tool call that is still running", () => {
    expect(projectionDeltaAnchor(page(range(1, 25), { running: [3] }))).toEqual({ index: 2, cursor: "c-2" });
  });

  it("has no anchor when the overlap covers the whole tail", () => {
    expect(projectionDeltaAnchor(page(range(1, 12)))).toBeNull();
  });
});

describe("applyProjectionDelta", () => {
  const held = {
    pages: [page(range(1, 3), { hasMore: true, nextCursor: "older" }), page(range(4, 25))],
    pageParams: [{ anchor: "tail" }, { anchor: "tail" }],
  };

  it("splices new rows after the anchor and keeps older pages and the tail's own cursor", () => {
    const next = applyProjectionDelta(held, page(range(10, 27)), "c-9");
    const ids = next?.pages.flatMap((p) => p.items.map((item) => item.event?.id));
    expect(ids).toEqual(range(1, 27));
    expect(next?.pages[0]).toBe(held.pages[0]);
    expect(next?.pages[1].next_cursor).toBeNull();
  });

  it("finds the anchor where it is now, after another refresh moved the tail", () => {
    const moved = { pages: [page(range(4, 30))], pageParams: [{ anchor: "tail" }] };
    const next = applyProjectionDelta(moved, page(range(10, 31)), "c-9");
    expect(next?.pages[0].items.map((item) => item.event?.id)).toEqual(range(4, 31));
  });

  it("keeps newer rows a later refresh already landed instead of an older delta", () => {
    const newer = { pages: [page(range(4, 30))], pageParams: [{ anchor: "tail" }] };
    expect(applyProjectionDelta(newer, page(range(10, 26)), "c-9")).toBe(newer);
  });

  it("continues the held rows with a delta from a rebuilt generation: ids are permanent", () => {
    // The host read on from the held anchor because that row kept its place in the rebuild.
    const next = applyProjectionDelta(held, page(range(10, 27), { generationId: "gen-2" }), "c-9");
    expect(next?.pages.flatMap((p) => p.items.map((item) => item.event?.id))).toEqual(range(1, 27));
    expect(next?.pages.at(-1)?.generation_id).toBe("gen-2");
  });

  it("refuses a delta that didn't reach the newest event, or a lost anchor", () => {
    expect(applyProjectionDelta(held, page(range(10, 27), { hasMore: true }), "c-9")).toBeNull();
    expect(applyProjectionDelta(held, page(range(10, 27)), "c-999")).toBeNull();
  });
});

describe("refreshAgentSessionProjectionTail with a delta", () => {
  beforeEach(() => vi.clearAllMocks());

  async function liveTranscript(sessionId: string, server: { tail: AgentSessionProjectionResponse }) {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const { result } = renderHook(
      () => useAgentSessionProjectionInfinite(sessionId, { limit: 200, initialPage: server.tail }),
      {
        wrapper: ({ children }: { children: ReactNode }) => (
          <QueryClientProvider client={queryClient}>{children}</QueryClientProvider>
        ),
      },
    );
    // Read `data` here: the hook re-renders only for properties it has handed out.
    await waitFor(() => expect(result.current.data?.pages).toHaveLength(1));
    // The first refresh reads the whole tail and starts the correction clock.
    await act(async () => {
      await refreshAgentSessionProjectionTail(queryClient, sessionId);
    });
    await waitFor(() => expect(result.current.isFetching).toBe(false));
    apiMocks.fetchAgentSessionProjection.mockClear();
    return { queryClient, result };
  }

  it("asks only for events after the newest settled row and splices them in", async () => {
    const server = { tail: page(range(1, 25)) };
    apiMocks.fetchAgentSessionProjection.mockImplementation(async (_id: string, options: { anchor?: string; cursor?: string }) =>
      options.anchor === "start" && options.cursor === "c-5" ? page(range(6, 27)) : server.tail,
    );
    const { queryClient, result } = await liveTranscript("delta-session", server);

    await act(async () => {
      await refreshAgentSessionProjectionTail(queryClient, "delta-session");
    });

    expect(apiMocks.fetchAgentSessionProjection).toHaveBeenCalledTimes(1);
    expect(apiMocks.fetchAgentSessionProjection).toHaveBeenCalledWith("delta-session", {
      limit: 200,
      anchor: "start",
      cursor: "c-5",
      branch_mode: "head",
    });
    const ids = () => result.current.data?.pages.flatMap((p) => p.items.map((item) => item.event?.id));
    await waitFor(() => expect(ids()).toEqual(range(1, 27)));
  });

  it("reads the whole tail when the delta is refused (a stale generation)", async () => {
    const server = { tail: page(range(1, 25)) };
    apiMocks.fetchAgentSessionProjection.mockImplementation(async (_id: string, options: { anchor?: string }) => {
      if (options.anchor === "start") throw Object.assign(new Error("stale_generation"), { status: 409 });
      return server.tail;
    });
    const { queryClient } = await liveTranscript("stale-session", server);
    server.tail = page(range(1, 26), { generationId: "gen-2" });

    await act(async () => {
      await refreshAgentSessionProjectionTail(queryClient, "stale-session");
    });

    const calls = apiMocks.fetchAgentSessionProjection.mock.calls.map((call) => call[1]);
    expect(calls[0]).toMatchObject({ anchor: "start", cursor: "c-5" });
    expect(calls.length).toBeGreaterThanOrEqual(2);
    expect(calls.at(-1)).toMatchObject({ limit: 200, anchor: "tail" });
    expect(calls.at(-1)?.cursor).toBeUndefined();
  });
});

describe("applyPushedProjectionDelta", () => {
  let sessionCounter = 0;
  function seeded(
    tail: AgentSessionProjectionResponse,
    branchMode: "head" | "all" = "head",
  ): { queryClient: QueryClient; sessionId: string; key: unknown[] } {
    sessionCounter += 1;
    const sessionId = `pushed-${sessionCounter}`;
    const queryClient = new QueryClient();
    const key = ["agent-session-projection-infinite", sessionId, { limit: 1000, branch_mode: branchMode }];
    queryClient.setQueryData(key, { pages: [tail], pageParams: [{ anchor: "tail" }] });
    return { queryClient, sessionId, key };
  }
  async function afterFullRead(queryClient: QueryClient, sessionId: string) {
    // A full tail read starts the once-a-minute correction clock.
    apiMocks.fetchAgentSessionProjection.mockResolvedValue(page(range(1, 30)));
    await refreshAgentSessionProjectionTail(queryClient, sessionId);
    apiMocks.fetchAgentSessionProjection.mockClear();
  }
  const pushed = (ids: number[], anchor: number) => ({ ...page(ids), anchor_cursor: `c-${anchor}` });

  it("splices the pushed rows after the anchor without reading anything", async () => {
    const { queryClient, sessionId, key } = seeded(page(range(1, 30)));
    await afterFullRead(queryClient, sessionId);
    queryClient.setQueryData(key, { pages: [page(range(1, 30))], pageParams: [{ anchor: "tail" }] });

    expect(applyPushedProjectionDelta(queryClient, sessionId, pushed(range(11, 32), 10))).toBe(true);
    const data = queryClient.getQueryData<{ pages: AgentSessionProjectionResponse[] }>(key);
    expect(data?.pages.at(-1)?.items.map((item) => item.event?.id)).toEqual(range(1, 32));
    expect(apiMocks.fetchAgentSessionProjection).not.toHaveBeenCalled();
  });

  it("declines when the held tail does not reach the pushed anchor", async () => {
    const { queryClient, sessionId } = seeded(page(range(1, 30)));
    await afterFullRead(queryClient, sessionId);
    expect(applyPushedProjectionDelta(queryClient, sessionId, pushed(range(41, 60), 40))).toBe(false);
  });

  it("declines when a tool call at or before the anchor is still running", async () => {
    const { queryClient, sessionId, key } = seeded(page(range(1, 30)));
    await afterFullRead(queryClient, sessionId);
    queryClient.setQueryData(key, { pages: [page(range(1, 30), { running: [8] })], pageParams: [{ anchor: "tail" }] });
    expect(applyPushedProjectionDelta(queryClient, sessionId, pushed(range(11, 31), 10))).toBe(false);
  });

  it("declines when the once-a-minute full read is due", () => {
    const { queryClient, sessionId } = seeded(page(range(1, 30)));
    expect(applyPushedProjectionDelta(queryClient, sessionId, pushed(range(11, 31), 10))).toBe(false);
  });

  it("declines for a view of every branch: the push carries head rows only", async () => {
    const { queryClient, sessionId } = seeded(page(range(1, 30)), "all");
    await afterFullRead(queryClient, sessionId);
    expect(applyPushedProjectionDelta(queryClient, sessionId, pushed(range(11, 31), 10))).toBe(false);
  });
});

describe("transcript revision on held pages", () => {
  beforeEach(() => vi.clearAllMocks());
  const held = (tail: AgentSessionProjectionResponse) => ({ pages: [tail], pageParams: [{ anchor: "tail" }] });

  it("carries the delta's revision onto the tail page", () => {
    const next = applyProjectionDelta(held(page(range(1, 25), { revision: 10 })), page(range(10, 27), { revision: 12 }), "c-9");
    expect(next?.pages.at(-1)?.transcript_revision).toBe(12);
  });

  it("treats a delta no newer than the held tail as already applied", () => {
    const current = held(page(range(1, 27), { revision: 12 }));
    expect(applyProjectionDelta(current, page(range(10, 26), { revision: 11 }), "c-9")).toBe(current);
    expect(applyProjectionDelta(current, page(range(10, 27), { revision: 12 }), "c-9")).toBe(current);
  });

  it("takes a newer delta that no longer serves a held row (a Claude settle pass hid it)", () => {
    // Dogfood 2026-12-11: the held tail kept a row the server stopped serving,
    // so every delta from the same anchor was taken for an older one and
    // dropped, and the page sat behind its own reads for up to a minute.
    const current = held(page(range(1, 25), { revision: 10 }));
    const served = range(10, 26).filter((id) => id !== 20 && id !== 21);
    const next = applyProjectionDelta(current, page(served, { revision: 12 }), "c-9");
    expect(next?.pages.at(-1)?.items.map((item) => item.event?.id)).toEqual([...range(1, 9), ...served]);
    expect(next?.pages.at(-1)?.transcript_revision).toBe(12);
  });

  it("catches up in one round when the server stopped serving a held row", async () => {
    const queryClient = new QueryClient();
    const sessionId = "settled";
    const key = ["agent-session-projection-infinite", sessionId, { limit: 200, branch_mode: "head" }];
    queryClient.setQueryData(key, held(page(range(1, 30), { revision: 20 })));
    // A full read starts the once-a-minute clock, so the next round is a delta.
    apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(page(range(1, 30), { revision: 20 }));
    await refreshAgentSessionProjectionTail(queryClient, sessionId);
    apiMocks.fetchAgentSessionProjection.mockClear();
    apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(page(range(11, 31).filter((id) => id !== 25 && id !== 26), { revision: 23 }));
    expect(await refreshAgentSessionProjectionTail(queryClient, sessionId)).toBe(true);
    expect(apiMocks.fetchAgentSessionProjection).toHaveBeenCalledTimes(1);
    expect(apiMocks.fetchAgentSessionProjection.mock.calls[0][1]).toMatchObject({ anchor: "start", cursor: "c-10" });
    expect(heldTranscriptRevision(queryClient, sessionId)).toBe(23);
    const ids = queryClient.getQueryData<{ pages: AgentSessionProjectionResponse[] }>(key)?.pages.at(-1)?.items.map((item) => item.event?.id);
    expect(ids).not.toContain(25);
    expect(ids).toContain(31);
  });

  it("reads the whole tail when asked, even where a delta would do", async () => {
    const queryClient = new QueryClient();
    const sessionId = "whole";
    const key = ["agent-session-projection-infinite", sessionId, { limit: 200, branch_mode: "head" }];
    queryClient.setQueryData(key, held(page(range(1, 30), { revision: 20 })));
    apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(page(range(1, 30), { revision: 20 }));
    await refreshAgentSessionProjectionTail(queryClient, sessionId);
    apiMocks.fetchAgentSessionProjection.mockClear();
    apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(page(range(1, 31), { revision: 22 }));
    await refreshAgentSessionProjectionTail(queryClient, sessionId, { whole: true });
    expect(apiMocks.fetchAgentSessionProjection.mock.calls[0][1]).toMatchObject({ anchor: "tail" });
    expect(heldTranscriptRevision(queryClient, sessionId)).toBe(22);
  });

  it("reports the lowest held tail revision, and null when one is unknown", () => {
    const queryClient = new QueryClient();
    expect(heldTranscriptRevision(queryClient, "rev")).toBeNull();
    queryClient.setQueryData(["agent-session-projection-infinite", "rev", { limit: 200, branch_mode: "head" }], held(page([1], { revision: 9 })));
    queryClient.setQueryData(["agent-session-projection-infinite", "rev", { limit: 200, branch_mode: "all" }], held(page([1], { revision: 7 })));
    expect(heldTranscriptRevision(queryClient, "rev")).toBe(7);
    queryClient.setQueryData(["agent-session-projection-infinite", "rev", { limit: 50, branch_mode: "head" }], held(page([1])));
    expect(heldTranscriptRevision(queryClient, "rev")).toBeNull();
  });

  it("never moves the held tail back to an older read", async () => {
    const queryClient = new QueryClient();
    const key = ["agent-session-projection-infinite", "monotonic", { limit: 200, branch_mode: "head" }];
    queryClient.setQueryData(key, held(page(range(1, 30), { revision: 20 })));
    // A full read that started before the newer rows landed.
    apiMocks.fetchAgentSessionProjection.mockResolvedValue(page(range(1, 28), { revision: 18 }));
    await refreshAgentSessionProjectionTail(queryClient, "monotonic");
    const data = queryClient.getQueryData<{ pages: AgentSessionProjectionResponse[] }>(key);
    expect(data?.pages.at(-1)?.transcript_revision).toBe(20);
    expect(data?.pages.at(-1)?.items).toHaveLength(30);
  });

  it("never moves back to an older read, even one from another generation", async () => {
    // The revision only rises, across a rebuild too: a lower one is an older read.
    const queryClient = new QueryClient();
    const key = ["agent-session-projection-infinite", "regen", { limit: 200, branch_mode: "head" }];
    queryClient.setQueryData(key, held(page(range(1, 30), { revision: 20 })));
    apiMocks.fetchAgentSessionProjection.mockResolvedValue(page(range(1, 5), { revision: 18, generationId: "gen-2" }));
    await refreshAgentSessionProjectionTail(queryClient, "regen");
    const data = queryClient.getQueryData<{ pages: AgentSessionProjectionResponse[] }>(key);
    expect(data?.pages.at(-1)?.items).toHaveLength(30);
    expect(data?.pages.at(-1)?.transcript_revision).toBe(20);
  });

  it("ends a round whose delta read ran out its deadline without a second read", async () => {
    const queryClient = new QueryClient();
    const sessionId = "deadline";
    const key = ["agent-session-projection-infinite", sessionId, { limit: 200, branch_mode: "head" }];
    queryClient.setQueryData(key, held(page(range(1, 30), { revision: 20 })));
    // Start the once-a-minute correction clock with a full read.
    apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(page(range(1, 30), { revision: 20 }));
    await refreshAgentSessionProjectionTail(queryClient, sessionId);
    apiMocks.fetchAgentSessionProjection.mockClear();
    apiMocks.fetchAgentSessionProjection.mockRejectedValue(new DOMException("signal timed out", "TimeoutError"));

    await expect(refreshAgentSessionProjectionTail(queryClient, sessionId)).resolves.toBe(false);
    expect(apiMocks.fetchAgentSessionProjection).toHaveBeenCalledTimes(1);
  });
});

describe("input rows", () => {
  type Item = AgentSessionProjectionResponse["items"][number];
  const inputItem = (
    clientRequestId: string,
    overrides: Partial<QueuedInputSummary> = {},
    placement: "anchored" | "tail" = "tail",
  ): Item => ({
    kind: "input",
    session_id: "s",
    timestamp: "2026-10-06T12:00:59Z",
    placement,
    input: {
      client_request_id: clientRequestId,
      text: "check the logs",
      intent: "auto",
      status: "delivering",
      created_at: "2026-10-06T12:00:59Z",
      turn: { turn_id: "t-1", state: "active", is_fresh: true },
      ...overrides,
    },
  });
  const withItems = (base: AgentSessionProjectionResponse, extra: Item[]) => ({ ...base, items: [...base.items, ...extra] });
  const held = (tail: AgentSessionProjectionResponse) => ({ pages: [tail], pageParams: [{ anchor: "tail" }] });
  const inputsOf = (data: { pages: AgentSessionProjectionResponse[] } | null | undefined) =>
    data?.pages.at(-1)?.items.filter((item) => item.kind === "input").map((item) => item.input?.status);

  it("takes a delta at the held revision when only its input rows changed (a console_turn wake)", () => {
    const current = held(withItems(page(range(1, 25), { revision: 12 }), [inputItem("web-1")]));
    const settled = withItems(page(range(10, 25), { revision: 12 }), [
      inputItem("web-1", { status: "delivered", turn: { turn_id: "t-1", state: "completed", is_fresh: true } }),
    ]);
    const next = applyProjectionDelta(current, settled, "c-9");
    expect(next).not.toBe(current);
    expect(inputsOf(next)).toEqual(["delivered"]);
    expect(next?.pages.at(-1)?.items.filter((item) => item.kind === "event").map((item) => item.event?.id)).toEqual(range(1, 25));
    expect(next?.pages.at(-1)?.transcript_revision).toBe(12);
    // The same rows again change nothing.
    expect(applyProjectionDelta(next!, settled, "c-9")).toBe(next);
  });

  describe("a read and a push at one transcript revision (inputs_seq)", () => {
    beforeEach(() => vi.clearAllMocks());
    const queued = () => inputItem("web-1", { status: "queued", intent: "follow_up", turn: null });
    const delivered = () =>
      inputItem("web-1", { status: "delivered", turn: { turn_id: "t-1", state: "completed", is_fresh: true } });
    const atSeq = (base: AgentSessionProjectionResponse, items: Item[], seq: number | null) => ({
      ...withItems(base, items),
      ...(seq === null ? {} : { inputs_seq: seq }),
    });

    // The read starts while the send is queued; a push at the same revision
    // shows it delivered; then the read lands.
    async function readRacingPush(whole: boolean, readSeq: number | null, readInput: Item) {
      const sessionId = `seq-race-${whole ? "whole" : "delta"}-${readSeq}`;
      const queryClient = new QueryClient();
      const key = ["agent-session-projection-infinite", sessionId, { limit: 1000, branch_mode: "head" }];
      const heldTail = atSeq(page(range(1, 25), { revision: 12 }), [queued()], 5);
      queryClient.setQueryData(key, held(heldTail));
      // A full read starts the correction clock, so the next round reads a delta.
      apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(heldTail);
      await refreshAgentSessionProjectionTail(queryClient, sessionId);

      const read = Promise.withResolvers<AgentSessionProjectionResponse>();
      apiMocks.fetchAgentSessionProjection.mockReturnValueOnce(read.promise);
      const round = refreshAgentSessionProjectionTail(queryClient, sessionId, { whole });
      await Promise.resolve();

      const push = { ...atSeq(page(range(10, 25), { revision: 12 }), [delivered()], 7), anchor_cursor: "c-9" };
      expect(applyPushedInputRows(queryClient, sessionId, push)).toBe(true);
      expect(inputsOf(queryClient.getQueryData(key))).toEqual(["delivered"]);

      const span = whole ? range(1, 25) : range(7, 25);
      read.resolve(atSeq(page(span, { revision: 12 }), [readInput], readSeq));
      await round;
      const data = queryClient.getQueryData<{ pages: AgentSessionProjectionResponse[] }>(key);
      return { data, calls: apiMocks.fetchAgentSessionProjection.mock.calls.map((call) => call[1]) };
    }

    it("keeps a pushed input when an older read at the same revision lands after it", async () => {
      for (const whole of [false, true]) {
        const { data, calls } = await readRacingPush(whole, 6, queued());
        expect(calls.at(-1)).toMatchObject(whole ? { anchor: "tail" } : { anchor: "start", cursor: "c-6" });
        expect(inputsOf(data)).toEqual(["delivered"]);
        expect(data?.pages.at(-1)?.inputs_seq).toBe(7);
      }
    });

    it("keeps a pushed input when a read at the same revision does not say when it read", async () => {
      for (const whole of [false, true]) {
        const { data } = await readRacingPush(whole, null, queued());
        expect(inputsOf(data)).toEqual(["delivered"]);
        expect(data?.pages.at(-1)?.inputs_seq).toBe(7);
      }
    });

    it("takes a read's inputs when they are newer than the push", async () => {
      const failed = inputItem("web-1", { status: "failed", last_error: "provider exited", turn: null });
      for (const whole of [false, true]) {
        const { data } = await readRacingPush(whole, 8, failed);
        expect(inputsOf(data)).toEqual(["failed"]);
        expect(data?.pages.at(-1)?.inputs_seq).toBe(8);
      }
    });

    it("takes newer rows read before a push the page applied, and owes their inputs a read until one is newer", async () => {
      for (const whole of [false, true]) {
        const sessionId = `seq-newer-${whole ? "whole" : "delta"}`;
        const queryClient = new QueryClient();
        const key = ["agent-session-projection-infinite", sessionId, { limit: 1000, branch_mode: "head" }];
        const heldTail = atSeq(page(range(1, 25), { revision: 12 }), [queued()], 5);
        queryClient.setQueryData(key, held(heldTail));
        apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(heldTail);
        await refreshAgentSessionProjectionTail(queryClient, sessionId);
        const push = { ...atSeq(page(range(10, 25), { revision: 12 }), [delivered()], 7), anchor_cursor: "c-9" };
        expect(applyPushedInputRows(queryClient, sessionId, push)).toBe(true);
        // The server answers from the round's cursor (or whole) at revision 13.
        const serve = (input: Item, seq: number | null, revision = 13) =>
          apiMocks.fetchAgentSessionProjection.mockImplementationOnce(async (_sid: string, params: { cursor?: string }) => {
            const from = params.cursor ? Number(params.cursor.slice(2)) + 1 : 1;
            return atSeq(page(range(from, 26), { revision }), [input], seq);
          });
        const data = () => queryClient.getQueryData<{ pages: AgentSessionProjectionResponse[] }>(key);
        // Every read is served below; one more fails the test's count.
        apiMocks.fetchAgentSessionProjection.mockImplementation(async () => {
          throw new Error("no read expected");
        });
        const round = async (...served: Array<[Item, number | null, number?]>) => {
          for (const [input, seq, revision] of served) serve(input, seq, revision);
          const before = apiMocks.fetchAgentSessionProjection.mock.calls.length;
          await refreshAgentSessionProjectionTail(queryClient, sessionId, { whole });
          return apiMocks.fetchAgentSessionProjection.mock.calls.length - before;
        };

        // Revision 13, its receipts read at seq 6: before the push. The round
        // reads once more at once, only once, and the server is still at 6.
        expect(await round([queued(), 6], [queued(), 6])).toBe(2);
        expect(data()?.pages.at(-1)?.transcript_revision).toBe(13);
        expect(data()?.pages.at(-1)?.items.filter((item) => item.kind === "event")).toHaveLength(26);
        expect(inputsOf(data())).toEqual(["queued"]);
        expect(heldInputsBehind(queryClient, sessionId)).toBe(true);

        // A newer revision that does not say when it read its inputs proves nothing.
        expect(await round([queued(), null, 14], [queued(), null, 14])).toBe(2);
        expect(data()?.pages.at(-1)?.transcript_revision).toBe(14);
        expect(heldInputsBehind(queryClient, sessionId)).toBe(true);

        expect(await round([delivered(), 8, 14])).toBe(1);
        expect(inputsOf(data())).toEqual(["delivered"]);
        expect(heldInputsBehind(queryClient, sessionId)).toBe(false);

        // Its one more read settles a round that leaves the tail owing, for
        // any caller (the rail's follower, a send's own read).
        expect(await round([queued(), 6, 15], [delivered(), 8, 15])).toBe(2);
        expect(data()?.pages.at(-1)?.transcript_revision).toBe(15);
        expect(inputsOf(data())).toEqual(["delivered"]);
        expect(heldInputsBehind(queryClient, sessionId)).toBe(false);
      }
    });
  });

  it("applies a pushed input-row change at the held revision, leaves other revisions, and declines a lost anchor", () => {
    const queryClient = new QueryClient();
    const key = ["agent-session-projection-infinite", "inputs-1", { limit: 1000, branch_mode: "head" }];
    queryClient.setQueryData(key, held(withItems(page(range(1, 25), { revision: 12 }), [inputItem("web-1")])));
    const push = (revision: number, anchor: number) => ({
      ...withItems(page(range(anchor + 1, 25), { revision }), [inputItem("web-1", { status: "failed", last_error: "provider exited" })]),
      anchor_cursor: `c-${anchor}`,
    });

    expect(applyPushedInputRows(queryClient, "inputs-1", push(11, 9))).toBe(true);
    expect(inputsOf(queryClient.getQueryData(key))).toEqual(["delivering"]);

    expect(applyPushedInputRows(queryClient, "inputs-1", push(12, 9))).toBe(true);
    expect(inputsOf(queryClient.getQueryData(key))).toEqual(["failed"]);

    expect(applyPushedInputRows(queryClient, "inputs-1", { ...push(12, 9), anchor_cursor: "c-999" })).toBe(false);

    // A view of every branch takes no push (head rows only): the caller reads.
    queryClient.setQueryData(
      ["agent-session-projection-infinite", "inputs-1", { limit: 1000, branch_mode: "all" }],
      held(withItems(page(range(1, 25), { revision: 12 }), [inputItem("web-1")])),
    );
    expect(applyPushedInputRows(queryClient, "inputs-1", push(12, 9))).toBe(false);
  });

  it("starts a delta read above an input that can still change: a send in delivery or a wake waiting for its turn", () => {
    const at = (position: number, item: Item) => {
      const base = page(range(1, 40));
      return { ...base, items: [...base.items.slice(0, position), item, ...base.items.slice(position)] };
    };
    const running = inputItem("web-1", { status: "delivered" }, "anchored");
    expect(projectionDeltaAnchor(at(5, running))).toEqual({ index: 5, cursor: "c-5" });
    const settled = inputItem("web-1", { status: "delivered", turn: { turn_id: "t-1", state: "completed" } }, "anchored");
    expect(projectionDeltaAnchor(at(5, settled))?.cursor).toBe("c-20");
    // A wake moves to where its turn starts; once started it stays put.
    const waiting = inputItem("wake:1", { origin: "wake" }, "anchored");
    expect(projectionDeltaAnchor(at(5, waiting))?.cursor).toBe("c-5");
    const started = inputItem(
      "wake:1",
      { origin: "wake", turn: { turn_id: "t-1", state: "active", is_fresh: true, started_at: "2026-10-06T12:00:59Z" } },
      "anchored",
    );
    expect(projectionDeltaAnchor(at(5, started))?.cursor).toBe("c-20");
  });

  describe("when a stream attaches", () => {
    beforeEach(() => {
      vi.clearAllMocks();
      apiMocks.fetchAgentSessionProjection.mockReset();
    });

    it("places an input the page never held, standing before a delta's rows, only with a whole-tail read", async () => {
      // Away: another client's steer, taken mid-turn after row 30, whose push
      // was lost; then twenty more rows.
      const sessionId = "attach-unseen";
      const queryClient = new QueryClient();
      const key = ["agent-session-projection-infinite", sessionId, { limit: 1000, branch_mode: "head" }];
      const heldTail = { ...page(range(1, 60), { revision: 12 }), inputs_sig: "aaaa", inputs_seq: 5 };
      queryClient.setQueryData(key, held(heldTail));
      apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(heldTail);
      await refreshAgentSessionProjectionTail(queryClient, sessionId);
      const steer = inputItem("web-9", { status: "delivered", intent: "steer", turn: { turn_id: "t-9", state: "active", is_fresh: true } }, "anchored");
      apiMocks.fetchAgentSessionProjection.mockImplementation(async (_sid: string, params: { cursor?: string }) => {
        const from = params.cursor ? Number(params.cursor.slice(2)) + 1 : 1;
        const rows = page(range(from, 80), { revision: 13 });
        const at = rows.items.findIndex((item) => item.event?.id === 30) + 1;
        const items = at > 0 ? [...rows.items.slice(0, at), steer, ...rows.items.slice(at)] : rows.items;
        return { ...rows, items, inputs_sig: "bbbb", inputs_seq: 9 };
      });
      const placed = () =>
        queryClient
          .getQueryData<{ pages: AgentSessionProjectionResponse[] }>(key)
          ?.pages.at(-1)
          ?.items.flatMap((item, index, items) => (item.kind === "input" ? [[items[index - 1]?.event?.id, item.input?.client_request_id]] : []));

      // A delta from the last twenty rows never meets it, and the page takes
      // the new fingerprint all the same.
      await refreshAgentSessionProjectionTail(queryClient, sessionId);
      expect(apiMocks.fetchAgentSessionProjection.mock.calls.at(-1)?.[1]).toMatchObject({ anchor: "start", cursor: "c-40" });
      expect(placed()).toEqual([]);
      expect(heldInputsMatch(queryClient, sessionId, "bbbb")).toBe(true);
      // The whole tail places it.
      await refreshAgentSessionProjectionTail(queryClient, sessionId, { whole: true });
      expect(placed()).toEqual([[30, "web-9"]]);
    });

    it("matches held input rows to the receipts an attach names, and keeps each read's fingerprint on the tail", async () => {
      const sessionId = "attach-sig";
      const queryClient = new QueryClient();
      const key = ["agent-session-projection-infinite", sessionId, { limit: 1000, branch_mode: "head" }];
      const signed = (base: AgentSessionProjectionResponse, sig: string, seq: number) => ({ ...base, inputs_sig: sig, inputs_seq: seq });
      // Nothing held: the caller compares the first read once it lands.
      expect(heldInputsMatch(queryClient, sessionId, "aaaa")).toBeNull();
      queryClient.setQueryData(key, held(page(range(1, 25), { revision: 12 })));
      // A tail without a fingerprint, or none to compare, does not match.
      expect(heldInputsMatch(queryClient, sessionId, "aaaa")).toBe(false);

      apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(signed(page(range(1, 25), { revision: 12 }), "aaaa", 5));
      await refreshAgentSessionProjectionTail(queryClient, sessionId);
      expect(heldInputsMatch(queryClient, sessionId, "aaaa")).toBe(true);
      expect(heldInputsMatch(queryClient, sessionId, "bbbb")).toBe(false);
      expect(heldInputsMatch(queryClient, sessionId, undefined)).toBe(false);

      // A read at the held revision whose receipts changed and whose rows
      // did not, then a newer revision: each leaves its fingerprint.
      apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(signed(page(range(6, 25), { revision: 12 }), "bbbb", 6));
      await refreshAgentSessionProjectionTail(queryClient, sessionId);
      expect(heldInputsMatch(queryClient, sessionId, "bbbb")).toBe(true);
      apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(signed(page(range(6, 26), { revision: 13 }), "cccc", 7));
      await refreshAgentSessionProjectionTail(queryClient, sessionId);
      expect(heldInputsMatch(queryClient, sessionId, "cccc")).toBe(true);
    });
  });

  describe("inputs held above the tail", () => {
    beforeEach(() => {
      vi.clearAllMocks();
      // Reads another test queued and did not make cannot answer these.
      apiMocks.fetchAgentSessionProjection.mockReset();
    });
    type Params = { anchor?: string; cursor?: string; limit?: number };
    const sinceRow = (cursor: string | undefined) => (cursor ? Number(cursor.slice(2)) + 1 : 26);
    const after = (row: number, items: Item[], extra: Item[]) => {
      const at = items.findIndex((item) => item.event?.id === row) + 1;
      return [...items.slice(0, at), ...extra, ...items.slice(at)];
    };

    type Server = {
      /** What a read of history (a cursor row on the older page) serves. */
      history: () => Item[];
      historyFails?: () => boolean;
      historySeq?: () => number;
      /** The head session a read of history serves (another: the read cannot go in place). */
      historyHead?: () => string;
      /** The inputs the tail ends with, and the inputs_seq it reads them at. */
      tailInputs?: () => Item[];
      tailSeq?: () => number;
      tailSig?: () => string;
      tailFails?: () => boolean;
    };
    const stamped = (base: AgentSessionProjectionResponse, seq: number | undefined) =>
      seq === undefined ? base : { ...base, inputs_seq: seq };

    // An older page (rows 1-25, the input after row `heldAfter`) and the tail
    // (26-50), at revision 12.
    async function olderPageHolding(sessionId: string, heldInput: Item, server: Server, heldAfter = 5, running: number[] = []) {
      const queryClient = new QueryClient();
      const key = ["agent-session-projection-infinite", sessionId, { limit: 1000, branch_mode: "head" }];
      const older = { ...page(range(1, 25), { revision: 12 }), items: after(heldAfter, page(range(1, 25), { running }).items, [heldInput]) };
      const tail = page(range(26, 50), { revision: 12 });
      queryClient.setQueryData(key, { pages: [older, tail], pageParams: [{ anchor: "tail", cursor: "c-26" }, { anchor: "tail" }] });
      const ofHistory = (params: Params) => params.cursor !== undefined && Number(params.cursor.slice(2)) <= 25;
      apiMocks.fetchAgentSessionProjection.mockImplementation(async (_sid: string, params: Params) => {
        if (ofHistory(params)) {
          if (server.historyFails?.()) throw new Error("503: the receipts could not be read");
          return stamped(
            { ...page([], { revision: 12 }), items: server.history(), has_more: true, head_session_id: server.historyHead?.() ?? "s" },
            server.historySeq?.(),
          );
        }
        // The tail, whole or from a delta's cursor.
        if (server.tailFails?.()) throw new Error("503: the receipts could not be read");
        const rows = page(range(sinceRow(params.cursor), 50), { revision: 12 });
        const sig = server.tailSig?.();
        return stamped(
          { ...rows, items: [...rows.items, ...(server.tailInputs?.() ?? [])], ...(sig === undefined ? {} : { inputs_sig: sig }) },
          server.tailSeq?.(),
        );
      });
      const pages = () => queryClient.getQueryData<{ pages: AgentSessionProjectionResponse[] }>(key)?.pages;
      const olderInputs = () =>
        pages()?.[0].items.flatMap((item, index, items) =>
          item.kind === "input" ? [[items[index - 1]?.event?.id, item.input?.status, item.input?.turn?.started_at ?? null]] : [],
        );
      const tailInputs = () => inputsOf({ pages: pages() ?? [] });
      const rereads = () =>
        (apiMocks.fetchAgentSessionProjection.mock.calls as Array<[string, Params]>).filter(([, params]) => ofHistory(params));
      return { queryClient, olderInputs, tailInputs, pages, rereads };
    }

    it("moves a wake held on an older page to where its turn started", async () => {
      const waiting = inputItem("wake:1", { origin: "wake", status: "queued" }, "anchored");
      const started = inputItem(
        "wake:1",
        { origin: "wake", status: "delivered", turn: { turn_id: "t-1", state: "active", is_fresh: true, started_at: "2026-10-06T12:00:20Z" } },
        "anchored",
      );
      const { queryClient, olderInputs, rereads } = await olderPageHolding("older-wake", waiting, {
        history: () => after(20, page(range(6, 25)).items, [started]),
      });
      expect(heldInputsMayMove(queryClient, "older-wake")).toBe(true);
      // A full round (it starts the correction clock), then a delta round.
      await refreshAgentSessionProjectionTail(queryClient, "older-wake");
      expect(rereads()).toHaveLength(1);
      expect(rereads()[0][1]).toMatchObject({ anchor: "start", cursor: "c-5", limit: 20 });
      expect(olderInputs()).toEqual([[20, "delivered", "2026-10-06T12:00:20Z"]]);
      expect(heldInputsMayMove(queryClient, "older-wake")).toBe(false);
      // Settled: the next round reads no history.
      await refreshAgentSessionProjectionTail(queryClient, "older-wake");
      expect(rereads()).toHaveLength(1);
    });

    it("drops an input held on an older page once its re-read no longer serves it (linked to its row)", async () => {
      // In delivery, so it may still move; the first round still serves it there.
      const sending = inputItem("web-1", { status: "delivered" }, "anchored");
      let linked = false;
      // Served after row 5: at the front of a read after row 5. Once linked,
      // row 6 is its transcript echo.
      const rows = () => page(range(6, 25)).items;
      const echo = (): Item[] => {
        const [first, ...rest] = rows();
        return [
          { ...first, event: { ...first.event!, role: "user", input_origin: { authored_via: "longhouse", client_request_id: "web-1" } } },
          ...rest,
        ];
      };
      const { queryClient, olderInputs, rereads } = await olderPageHolding("older-linked", sending, {
        history: () => (linked ? echo() : [sending, ...rows()]),
        // The tail was read before the re-read: only a move would owe it a read.
        historySeq: () => 6,
        tailSeq: () => 5,
      });
      await refreshAgentSessionProjectionTail(queryClient, "older-linked");
      expect(rereads()).toHaveLength(1);
      expect(olderInputs()).toEqual([[5, "delivered", null]]);
      // The next round is a delta; its read of history no longer serves the input.
      linked = true;
      await refreshAgentSessionProjectionTail(queryClient, "older-linked");
      expect(rereads()).toHaveLength(2);
      expect(apiMocks.fetchAgentSessionProjection.mock.calls.at(-2)?.[1]).toMatchObject({ anchor: "start", cursor: "c-30" });
      expect(olderInputs()).toEqual([]);
      expect(heldInputsMayMove(queryClient, "older-linked")).toBe(false);
      expect(heldInputsBehind(queryClient, "older-linked")).toBe(false);
    });

    it("fails the round when the re-read of a moving input above the tail fails, and settles it on the next", async () => {
      const sending = inputItem("web-1", { status: "delivering" }, "anchored");
      const delivered = inputItem("web-1", { status: "delivered", turn: { turn_id: "t-1", state: "completed", is_fresh: true } }, "anchored");
      let down = true;
      const { queryClient, olderInputs } = await olderPageHolding("older-503", sending, {
        history: () => [delivered, ...page(range(6, 25)).items],
        historyFails: () => down,
        tailSig: () => "aaaa",
      });
      // The tail lands; the read for the input above it does not.
      await expect(refreshAgentSessionProjectionTail(queryClient, "older-503")).resolves.toBe(false);
      expect(olderInputs()).toEqual([[5, "delivering", null]]);
      // What a page mounting now sees: a tail whose receipts are current,
      // and in the cache, an input above it the pass has not read.
      expect(heldInputsMatch(queryClient, "older-503", "aaaa")).toBe(true);
      expect(inputsAboveTailUnread(queryClient, "older-503")).toBe(true);
      down = false;
      await expect(refreshAgentSessionProjectionTail(queryClient, "older-503")).resolves.toBe(true);
      expect(olderInputs()).toEqual([[5, "delivered", null]]);
    });

    it("owes the tail a read when a re-read drops a wake that moved, unless the tail was read as late", async () => {
      const waiting = inputItem("wake:1", { origin: "wake", status: "queued" }, "anchored");
      const started = inputItem(
        "wake:1",
        { origin: "wake", status: "delivered", turn: { turn_id: "t-1", state: "active", is_fresh: true, started_at: "2026-10-06T12:00:50Z" } },
        "anchored",
      );
      for (const tailReadLate of [false, true]) {
        const sessionId = `older-moved-${tailReadLate}`;
        // The wake's turn starts at seq 6: it moves to the newest rows, which
        // the re-read (at seq 6) does not reach.
        let tailSeq = tailReadLate ? 6 : 5;
        const { queryClient, olderInputs, tailInputs } = await olderPageHolding(sessionId, waiting, {
          history: () => page(range(6, 25)).items,
          historySeq: () => 6,
          tailInputs: () => (tailSeq >= 6 ? [started] : []),
          tailSeq: () => tailSeq,
        });
        await refreshAgentSessionProjectionTail(queryClient, sessionId);
        expect(olderInputs()).toEqual([]);
        expect(tailInputs()).toEqual(tailReadLate ? ["delivered"] : []);
        expect(heldInputsBehind(queryClient, sessionId)).toBe(!tailReadLate);
        // The read it owes places the wake.
        tailSeq = 6;
        await refreshAgentSessionProjectionTail(queryClient, sessionId);
        expect(tailInputs()).toEqual(["delivered"]);
        expect(heldInputsBehind(queryClient, sessionId)).toBe(false);
      }
    });

    it("fails the round when a re-read of a running call fails before a moving input is read", async () => {
      const sending = inputItem("web-1", { status: "delivering" }, "anchored");
      // Row 2 is a call still running: the full round reads it first.
      const { queryClient, rereads } = await olderPageHolding("older-call-503", sending, { history: () => [], historyFails: () => true }, 5, [2]);
      await expect(refreshAgentSessionProjectionTail(queryClient, "older-call-503")).resolves.toBe(false);
      expect(rereads().map(([, params]) => params.cursor)).toEqual(["c-1"]);
    });

    it("leaves the moving inputs a round's reads did not reach to the next round, and fails the round until then", async () => {
      // Four moving inputs on an older page, more than one read apart.
      const marks = [5, 30, 55, 80];
      for (const settles of [true, false]) {
        const sessionId = `older-four-${settles}`;
        apiMocks.fetchAgentSessionProjection.mockClear();
        const queryClient = new QueryClient();
        const key = ["agent-session-projection-infinite", sessionId, { limit: 1000, branch_mode: "head" }];
        const sending = (row: number) => inputItem(`web-${row}`, { status: "delivering" }, "anchored");
        const served = (row: number) =>
          settles
            ? inputItem(`web-${row}`, { status: "delivered", turn: { turn_id: "t-1", state: "completed", is_fresh: true } }, "anchored")
            : sending(row);
        const older = page(range(1, 100), { revision: 12 });
        older.items = older.items.flatMap((item) => (marks.includes(item.event!.id) ? [item, sending(item.event!.id)] : [item]));
        queryClient.setQueryData(key, {
          pages: [older, page(range(101, 125), { revision: 12 })],
          pageParams: [{ anchor: "tail", cursor: "c-101" }, { anchor: "tail" }],
        });
        apiMocks.fetchAgentSessionProjection.mockImplementation(async (_sid: string, params: { cursor?: string }) => {
          const row = params.cursor ? Number(params.cursor.slice(2)) : null;
          if (row !== null && row <= 100) {
            // A read after an input's row serves it at the front.
            const rows = page(range(row + 1, row + 20), { revision: 12 });
            return { ...rows, items: [served(row), ...rows.items], has_more: true };
          }
          return page(range(row === null ? 101 : row + 1, 125), { revision: 12 });
        });
        const rereadFrom = () =>
          (apiMocks.fetchAgentSessionProjection.mock.calls as Array<[string, { cursor?: string }]>)
            .map(([, params]) => params.cursor)
            .filter((cursor) => cursor !== undefined && Number(cursor.slice(2)) <= 100);
        const statuses = () =>
          queryClient
            .getQueryData<{ pages: AgentSessionProjectionResponse[] }>(key)
            ?.pages[0].items.filter((item) => item.kind === "input")
            .map((item) => item.input?.status);

        // Three reads a round: the fourth input waits, and the round has not landed.
        await expect(refreshAgentSessionProjectionTail(queryClient, sessionId)).resolves.toBe(false);
        expect(rereadFrom()).toEqual(["c-5", "c-30", "c-55"]);
        // The caller owes the rest a read, whatever started the round.
        expect(inputsAboveTailUnread(queryClient, sessionId)).toBe(true);
        // The next round reads only the rest, even of inputs still moving.
        await expect(refreshAgentSessionProjectionTail(queryClient, sessionId)).resolves.toBe(true);
        expect(rereadFrom()).toEqual(["c-5", "c-30", "c-55", "c-80"]);
        // The pass closed. Inputs still moving are the next pass's: a round
        // that does not land before reading them owes them again.
        expect(inputsAboveTailUnread(queryClient, sessionId)).toBe(!settles);
        expect(statuses()).toEqual(Array(4).fill(settles ? "delivered" : "delivering"));
        if (settles) continue;

        // Still moving: the next round starts another pass. A change in the
        // middle of it makes what the pass read stale; the input read least
        // recently goes first.
        await expect(refreshAgentSessionProjectionTail(queryClient, sessionId)).resolves.toBe(false);
        expect(rereadFrom().slice(4)).toEqual(["c-5", "c-30", "c-55"]);
        markInputsAboveTailStale(queryClient, sessionId);
        await expect(refreshAgentSessionProjectionTail(queryClient, sessionId)).resolves.toBe(false);
        expect(rereadFrom().slice(7)).toEqual(["c-80", "c-5", "c-30"]);
        await expect(refreshAgentSessionProjectionTail(queryClient, sessionId)).resolves.toBe(true);
        expect(rereadFrom().slice(10)).toEqual(["c-55"]);

        // A pass left open goes with its view's query: the same view read
        // anew starts its own.
        await expect(refreshAgentSessionProjectionTail(queryClient, sessionId)).resolves.toBe(false);
        expect(rereadFrom().slice(11)).toEqual(["c-5", "c-30", "c-55"]);
        const pages = queryClient.getQueryData(key);
        queryClient.removeQueries({ queryKey: key, exact: true });
        queryClient.setQueryData(key, pages);
        await expect(refreshAgentSessionProjectionTail(queryClient, sessionId)).resolves.toBe(false);
        expect(rereadFrom().slice(14)).toEqual(["c-5", "c-30", "c-55"]);
      }
    });

    it("fails a round whose one more tail read fails while the tail owes a moved input, until a retry lands it", async () => {
      const waiting = inputItem("wake:1", { origin: "wake", status: "queued" }, "anchored");
      const started = inputItem(
        "wake:1",
        { origin: "wake", status: "delivered", turn: { turn_id: "t-1", state: "active", is_fresh: true, started_at: "2026-10-06T12:00:50Z" } },
        "anchored",
      );
      // The tail is read at seq 5; the re-read at seq 6 finds the wake gone to
      // the newest rows; the one more tail read that owes fails.
      let tailSeq = 5;
      let tailReads = 0;
      let down = true;
      const { queryClient, olderInputs, tailInputs } = await olderPageHolding("older-moved-503", waiting, {
        history: () => page(range(6, 25)).items,
        historySeq: () => 6,
        tailInputs: () => (tailSeq >= 6 ? [started] : []),
        tailSeq: () => tailSeq,
        tailFails: () => down && ++tailReads > 1,
      });
      await expect(refreshAgentSessionProjectionTail(queryClient, "older-moved-503")).resolves.toBe(false);
      // Held nowhere: only the owed tail read brings it.
      expect(olderInputs()).toEqual([]);
      expect(tailInputs()).toEqual([]);
      expect(heldInputsBehind(queryClient, "older-moved-503")).toBe(true);
      expect(inputsAboveTailUnread(queryClient, "older-moved-503")).toBe(false);
      down = false;
      tailSeq = 6;
      await expect(refreshAgentSessionProjectionTail(queryClient, "older-moved-503")).resolves.toBe(true);
      expect(tailInputs()).toEqual(["delivered"]);
      expect(heldInputsBehind(queryClient, "older-moved-503")).toBe(false);
    });

    it("leaves an input owed when its re-read cannot go in place, and reads it once a round", async () => {
      const sending = inputItem("web-1", { status: "delivering" }, "anchored");
      const delivered = inputItem("web-1", { status: "delivered", turn: { turn_id: "t-1", state: "completed", is_fresh: true } }, "anchored");
      // The read answers for another head session than the page holds.
      let head = "s-continued";
      const { queryClient, olderInputs, rereads } = await olderPageHolding("older-unplaced", sending, {
        history: () => [delivered, ...page(range(6, 25)).items],
        historyHead: () => head,
      });
      await expect(refreshAgentSessionProjectionTail(queryClient, "older-unplaced")).resolves.toBe(false);
      expect(rereads()).toHaveLength(1);
      expect(olderInputs()).toEqual([[5, "delivering", null]]);
      expect(inputsAboveTailUnread(queryClient, "older-unplaced")).toBe(true);
      head = "s";
      await expect(refreshAgentSessionProjectionTail(queryClient, "older-unplaced")).resolves.toBe(true);
      expect(olderInputs()).toEqual([[5, "delivered", null]]);
    });

    it("puts two re-reads of one page in place in the order they read, the newer last", async () => {
      // A push naming a call held above the tail re-reads it in the
      // background; the input there then links to its row, and the round that
      // change starts re-reads the same page.
      const sessionId = "older-overlap";
      const queryClient = new QueryClient();
      const key = ["agent-session-projection-infinite", sessionId, { limit: 1000, branch_mode: "head" }];
      const sending = inputItem("web-1", { status: "delivering" }, "anchored");
      const withCall = (items: Item[], done: boolean) =>
        items.map((item) =>
          item.event?.id === 3
            ? { ...item, event: { ...item.event, tool_call_id: "call-3", tool_call_state: done ? null : ("running" as const) } }
            : item,
        );
      const echoAt20 = (items: Item[]) =>
        items.map((item) =>
          item.event?.id === 20
            ? { ...item, event: { ...item.event, role: "user", input_origin: { authored_via: "longhouse", client_request_id: "web-1" } } }
            : item,
        );
      const older = { ...page(range(1, 25), { revision: 12 }), items: after(5, withCall(page(range(1, 25)).items, false), [sending]) };
      queryClient.setQueryData(key, {
        pages: [older, page(range(26, 50), { revision: 12 })],
        pageParams: [{ anchor: "tail", cursor: "c-26" }, { anchor: "tail" }],
      });
      let callDone = false;
      let linked = false;
      let holdNext = false;
      const heldReads: Array<() => void> = [];
      apiMocks.fetchAgentSessionProjection.mockImplementation(async (_sid: string, params: Params) => {
        const row = params.cursor ? Number(params.cursor.slice(2)) : null;
        if (row !== null && row <= 25) {
          // What the server holds when the read reaches it.
          const rows = withCall(page(range(row + 1, row + 20)).items, callDone);
          const response = linked
            ? { ...page([], { revision: 13 }), items: echoAt20(rows), has_more: true, inputs_seq: 8 }
            : { ...page([], { revision: 13 }), items: after(5, rows, [sending]), has_more: true, inputs_seq: 6 };
          if (!holdNext) return response;
          holdNext = false;
          return new Promise<AgentSessionProjectionResponse>((resolve) => heldReads.push(() => resolve(response)));
        }
        // The tail; row 51, once there, is the call's result.
        const revision = callDone ? 13 : 12;
        const rows = page(range(row === null ? 26 : row + 1, callDone ? 51 : 50), { revision });
        return { ...rows, items: rows.items.map((item) => (item.event?.id === 51 ? { ...item, event: { ...item.event, tool_call_id: "call-3" } } : item)) };
      });
      const olderPage = () => queryClient.getQueryData<{ pages: AgentSessionProjectionResponse[] }>(key)?.pages[0];
      // A full round starts the correction clock, so the push applies.
      await refreshAgentSessionProjectionTail(queryClient, sessionId);

      callDone = true;
      holdNext = true;
      const result = { ...page([51], { revision: 13 }), anchor_cursor: "c-50" };
      result.items = result.items.map((item) => ({ ...item, event: { ...item.event!, tool_call_id: "call-3" } }));
      expect(applyPushedProjectionDelta(queryClient, sessionId, result)).toBe(true);
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(heldReads).toHaveLength(1);

      linked = true;
      markInputsAboveTailStale(queryClient, sessionId);
      const round = refreshAgentSessionProjectionTail(queryClient, sessionId);
      await new Promise((resolve) => setTimeout(resolve, 10));
      // The push's read, from before the link, lands last.
      heldReads.shift()?.();
      await new Promise((resolve) => setTimeout(resolve, 10));
      await round;
      expect(olderPage()?.items.filter((item) => item.kind === "input")).toEqual([]);
      expect(olderPage()?.items.find((item) => item.event?.id === 3)?.event?.tool_call_state).toBeNull();
      expect(olderPage()?.items.find((item) => item.event?.id === 20)?.event?.input_origin?.client_request_id).toBe("web-1");
    });

    it("keeps an input that leads the oldest loaded page in its place when it is read again", async () => {
      // Nothing stands before row 1: the read back from row 1 serves the input alone.
      const sending = inputItem("web-1", { status: "delivering" }, "anchored");
      const delivered = inputItem("web-1", { status: "delivered", turn: { turn_id: "t-1", state: "active", is_fresh: true } }, "anchored");
      const { queryClient, pages, rereads } = await olderPageHolding("older-leading", sending, { history: () => [delivered] }, 0);
      await refreshAgentSessionProjectionTail(queryClient, "older-leading");
      expect(rereads()[0][1]).toMatchObject({ anchor: "tail", cursor: "c-1", limit: 1 });
      const order = pages()?.[0].items.slice(0, 3).map((item) => item.event?.id ?? item.input?.status);
      expect(order).toEqual(["delivered", 1, 2]);
    });
  });

  describe("a delta past an input that may move", () => {
    beforeEach(() => {
      vi.clearAllMocks();
      apiMocks.fetchAgentSessionProjection.mockReset();
    });
    const turnOf = (data: { pages: AgentSessionProjectionResponse[] } | undefined) =>
      data?.pages.at(-1)?.items.filter((item) => item.kind === "input").map((item) => item.input?.turn?.state ?? null);
    const placed = (data: { pages: AgentSessionProjectionResponse[] } | undefined) =>
      data?.pages.at(-1)?.items.flatMap((item, index, items) =>
        item.kind === "input" ? [[items[index - 1]?.event?.id ?? null, item.input?.client_request_id]] : [],
      );

    it("declines a push that starts after a held input that may move, and the round reads from above it and settles it", async () => {
      const sessionId = "push-past-moving";
      const queryClient = new QueryClient();
      const key = ["agent-session-projection-infinite", sessionId, { limit: 1000, branch_mode: "head" }];
      // A send delivered into a turn that runs, 40 rows back.
      const running = inputItem("web-1", { status: "delivered", turn: { turn_id: "t-1", state: "active", is_fresh: true } }, "anchored");
      const settled = inputItem("web-1", { status: "delivered", turn: { turn_id: "t-1", state: "completed", is_fresh: true } }, "anchored");
      const rows = page(range(1, 60)).items;
      const heldTail = { ...page(range(1, 60), { revision: 12 }), items: [...rows.slice(0, 20), running, ...rows.slice(20)] };
      queryClient.setQueryData(key, held(heldTail));
      // A full round starts the correction clock, so pushes may apply.
      apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(heldTail);
      await refreshAgentSessionProjectionTail(queryClient, sessionId);

      // The turn ends: the server pushes the newest rows, which do not reach the send.
      const push = (revision: number, ids: number[]) => ({ ...page(ids, { revision }), anchor_cursor: `c-${ids[0] - 1}` });
      expect(applyPushedInputRows(queryClient, sessionId, push(12, range(41, 60)))).toBe(false);
      expect(applyPushedProjectionDelta(queryClient, sessionId, push(13, range(41, 61)))).toBe(false);
      expect(turnOf(queryClient.getQueryData(key))).toEqual(["active"]);

      // The round reads from above it; a read after row 20 serves it first.
      apiMocks.fetchAgentSessionProjection.mockImplementationOnce(async () => {
        const fresh = page(range(21, 61), { revision: 13 });
        return { ...fresh, items: [settled, ...fresh.items] };
      });
      await expect(refreshAgentSessionProjectionTail(queryClient, sessionId)).resolves.toBe(true);
      expect(apiMocks.fetchAgentSessionProjection.mock.calls.at(-1)?.[1]).toMatchObject({ anchor: "start", cursor: "c-20" });
      expect(turnOf(queryClient.getQueryData(key))).toEqual(["completed"]);
      expect(placed(queryClient.getQueryData(key))).toEqual([[20, "web-1"]]);
    });

    it("applies a transcript-only push past a held input that may move, and declines the same push when its burst moved inputs", async () => {
      // Only a receipt, turn or runtime write moves an input, so a push whose
      // burst held none leaves the send where it is.
      const sessionId = "push-past-moving-transcript-only";
      const queryClient = new QueryClient();
      const key = ["agent-session-projection-infinite", sessionId, { limit: 1000, branch_mode: "head" }];
      const running = inputItem("web-1", { status: "delivered", turn: { turn_id: "t-1", state: "active", is_fresh: true } }, "anchored");
      const rows = page(range(1, 60)).items;
      const heldTail = {
        ...page(range(1, 60), { revision: 12 }),
        items: [...rows.slice(0, 20), running, ...rows.slice(20)],
        inputs_sig: "receipts-1",
      };
      queryClient.setQueryData(key, held(heldTail));
      apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(heldTail);
      await refreshAgentSessionProjectionTail(queryClient, sessionId);
      const tailHeld = () => queryClient.getQueryData<{ pages: AgentSessionProjectionResponse[] }>(key)?.pages.at(-1);
      const rowsHeld = () => tailHeld()?.items.length;

      const push = (revision: number, ids: number[]) => ({
        ...page(ids, { revision }),
        anchor_cursor: `c-${ids[0] - 1}`,
        inputs_sig: "receipts-2",
      });
      expect(applyPushedInputRows(queryClient, sessionId, push(12, range(41, 60)), { inputsMoved: true })).toBe(false);
      expect(applyPushedProjectionDelta(queryClient, sessionId, push(13, range(41, 61)), { inputsMoved: true })).toBe(false);
      expect(rowsHeld()).toBe(61);

      expect(applyPushedProjectionDelta(queryClient, sessionId, push(13, range(41, 61)), { inputsMoved: false })).toBe(true);
      expect(rowsHeld()).toBe(62);
      expect(turnOf(queryClient.getQueryData(key))).toEqual(["active"]);
      expect(placed(queryClient.getQueryData(key))).toEqual([[20, "web-1"]]);
      expect(apiMocks.fetchAgentSessionProjection).toHaveBeenCalledTimes(1);
      // The send kept the state it was read with, so the tail keeps the
      // receipts it was read at: an attach that names newer ones reads it.
      expect(tailHeld()?.inputs_sig).toBe("receipts-1");
    });

    it("takes a delta's receipts fingerprint when no held input that may move stands at or before its anchor", () => {
      const rows = page(range(1, 60), { revision: 12 });
      const settled = inputItem("web-1", { status: "delivered", turn: { turn_id: "t-1", state: "completed", is_fresh: true } }, "anchored");
      const heldTail = { ...rows, items: [...rows.items.slice(0, 20), settled, ...rows.items.slice(20)], inputs_sig: "receipts-1" };
      const delta = { ...page(range(41, 61), { revision: 13 }), inputs_sig: "receipts-2" };
      expect(applyProjectionDelta(held(heldTail), delta, "c-40")?.pages.at(-1)?.inputs_sig).toBe("receipts-2");
    });

    it("reads the whole tail when a delta drops a held input that may move without carrying or echoing it", async () => {
      // A queued follow-up held at the tail; its turn started before the
      // delta's rows, so the delta neither carries it nor shows it linked.
      const followUp = inputItem("web-2", { status: "queued", intent: "follow_up", turn: null });
      const heldTail = withItems(page(range(1, 25), { revision: 12 }), [followUp]);
      // A delta read starts from the last twenty rows (after row 6).
      const dropping = page(range(7, 26), { revision: 13 });
      expect(applyProjectionDelta(held(heldTail), dropping, "c-6")).toBeNull();
      // At the held revision too.
      expect(applyProjectionDelta(held(heldTail), page(range(7, 25), { revision: 12 }), "c-6")).toBeNull();

      const sessionId = "delta-drops-moving";
      const queryClient = new QueryClient();
      const key = ["agent-session-projection-infinite", sessionId, { limit: 1000, branch_mode: "head" }];
      queryClient.setQueryData(key, held(heldTail));
      apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(heldTail);
      await refreshAgentSessionProjectionTail(queryClient, sessionId);
      // The delta from above it drops it; the whole tail places it where its
      // turn started.
      const started = inputItem(
        "web-2",
        { status: "delivered", intent: "follow_up", turn: { turn_id: "t-2", state: "active", is_fresh: true, started_at: "2026-10-06T12:00:03Z" } },
        "anchored",
      );
      const whole = page(range(1, 26), { revision: 13 });
      apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(dropping);
      apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce({ ...whole, items: [...whole.items.slice(0, 3), started, ...whole.items.slice(3)] });
      await expect(refreshAgentSessionProjectionTail(queryClient, sessionId)).resolves.toBe(true);
      const reads = apiMocks.fetchAgentSessionProjection.mock.calls.slice(-2).map(([, params]) => params);
      expect(reads[0]).toMatchObject({ anchor: "start", cursor: "c-6" });
      expect(reads[1]).toMatchObject({ anchor: "tail" });
      expect(reads[1]).not.toHaveProperty("cursor");
      expect(placed(queryClient.getQueryData(key))).toEqual([[3, "web-2"]]);
    });

    it("applies that delta when a row in it carries the input's request id", () => {
      const followUp = inputItem("web-2", { status: "queued", intent: "follow_up", turn: null });
      const heldTail = withItems(page(range(1, 25), { revision: 12 }), [followUp]);
      const rows = page(range(7, 26), { revision: 13 });
      const last = rows.items.at(-1)!;
      const echo: Item = {
        ...last,
        event: { ...last.event!, role: "user", input_origin: { authored_via: "longhouse", client_request_id: "web-2" } },
      };
      const next = applyProjectionDelta(held(heldTail), { ...rows, items: [...rows.items.slice(0, -1), echo] }, "c-6");
      expect(next).not.toBeNull();
      expect(placed(next ?? undefined)).toEqual([]);
      expect(next?.pages.at(-1)?.items.at(-1)?.event?.input_origin?.client_request_id).toBe("web-2");
    });
  });

  it("keeps one copy of an input held twice, where the later copy stands", () => {
    // The held page has the wake where it waited; a newer read placed it
    // where its turn started.
    const waiting = inputItem("wake:1", { origin: "wake", status: "queued" }, "anchored");
    const started = inputItem("wake:1", { origin: "wake", status: "delivered" }, "anchored");
    const settled = settleInputItems([...page([1]).items, waiting, ...page([2, 3]).items, started, ...page([4]).items]);
    expect(settled.map((item) => item.event?.id ?? item.input?.status)).toEqual([1, 2, 3, "delivered", 4]);
  });

  it("drops an input once the page holds the row carrying its request id, and keeps tail inputs below new rows", () => {
    const echoed = page([26]).items[0];
    const echo: Item = {
      ...echoed,
      event: { ...echoed.event!, role: "user", input_origin: { authored_via: "longhouse", client_request_id: "web-1" } },
    };
    const anchored = inputItem("web-2", {}, "anchored");
    const settled = settleInputItems([...page([24]).items, inputItem("web-1"), anchored, inputItem("web-3"), ...page([25]).items, echo]);
    expect(settled.map((item) => item.event?.id ?? item.input?.client_request_id)).toEqual([24, "web-2", 25, 26, "web-3"]);
  });

  it("says when a page read by scrolling back undid a write that landed meanwhile, or holds an input that may move", async () => {
    vi.clearAllMocks();
    const sessionId = "scroll-back";
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const options = agentSessionProjectionPagesOptions(sessionId, {
      limit: 25,
      initialPage: page(range(76, 100), { revision: 12, hasMore: true, nextCursor: "c-76" }),
    });
    const observer = new InfiniteQueryObserver(queryClient, options);
    const unsubscribe = observer.subscribe(() => {});
    const told: boolean[] = [];
    const stop = watchScrollBack(queryClient, sessionId, (undone) => told.push(undone));
    const settle = () => new Promise((resolve) => setTimeout(resolve, 0));
    try {
      // An older page with nothing that may move, and nothing landed meanwhile.
      apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(page(range(51, 75), { hasMore: true, nextCursor: "c-51" }));
      await observer.fetchPreviousPage();
      await settle();
      expect(told).toEqual([]);

      // A push lands on the tail while the next older page is read: the
      // read's result puts the tail it began with back.
      let land: (value: AgentSessionProjectionResponse) => void = () => {};
      apiMocks.fetchAgentSessionProjection.mockImplementationOnce(() => new Promise((resolve) => (land = resolve)));
      const reading = observer.fetchPreviousPage();
      await waitFor(() => expect(apiMocks.fetchAgentSessionProjection).toHaveBeenCalledTimes(2));
      queryClient.setQueryData<{ pages: AgentSessionProjectionResponse[]; pageParams: unknown[] }>(options.queryKey, (current) =>
        current ? { ...current, pages: [...current.pages.slice(0, -1), { ...current.pages.at(-1)!, transcript_revision: 13 }] } : current,
      );
      land(page(range(26, 50), { hasMore: true, nextCursor: "c-26" }));
      await reading;
      await settle();
      expect(told).toEqual([true]);
      expect(heldTranscriptRevision(queryClient, sessionId)).toBe(12);

      // An older page holding an input a turn change may have passed while
      // it was read.
      const running = inputItem("web-1", { status: "delivered", turn: { turn_id: "t-1", state: "active", is_fresh: true } }, "anchored");
      apiMocks.fetchAgentSessionProjection.mockResolvedValueOnce(
        withItems(page(range(1, 25), { hasMore: true, nextCursor: "c-1" }), [running]),
      );
      await observer.fetchPreviousPage();
      await settle();
      expect(told).toEqual([true, false]);
    } finally {
      stop();
    }
    // A watch that begins while a read back runs (the page's effect started
    // again) cannot know what landed before it: the read counts as undoing.
    let land: (value: AgentSessionProjectionResponse) => void = () => {};
    apiMocks.fetchAgentSessionProjection.mockImplementationOnce(() => new Promise((resolve) => (land = resolve)));
    const reading = observer.fetchPreviousPage();
    await waitFor(() => expect(apiMocks.fetchAgentSessionProjection).toHaveBeenCalledTimes(4));
    const restarted: boolean[] = [];
    const stopRestarted = watchScrollBack(queryClient, sessionId, (undone) => restarted.push(undone));
    try {
      land(page(range(-24, 0)));
      await reading;
      await settle();
      expect(restarted).toEqual([true]);
    } finally {
      stopRestarted();
      unsubscribe();
    }
  });
});
