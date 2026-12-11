/**
 * The paged transcript keeps what the reader had when a tail read does not
 * overlap the held pages, and rows held above the tail keep updating.
 * A fake host pages its rows the way the server does: a tail read returns the
 * newest `limit` rows before a cursor, a forward read the `limit` rows after one.
 */
import { act, renderHook, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  applyPushedProjectionDelta,
  heldTranscriptRevision,
  refreshAgentSessionProjectionTail,
  useAgentSessionProjectionInfinite,
} from "../useAgentSessions";
import { ApiError } from "../base";
import type { AgentSessionProjectionResponse } from "../index";

const apiMocks = vi.hoisted(() => ({
  fetchAgentSessions: vi.fn(),
  fetchAgentSessionProjection: vi.fn(),
  fetchAgentSessionWorkspace: vi.fn(),
  fetchAgentFilters: vi.fn(),
  fetchRecall: vi.fn(),
  fetchRecallContext: vi.fn(),
}));

vi.mock("../index", () => apiMocks);

const range = (from: number, to: number) => Array.from({ length: to - from + 1 }, (_, i) => from + i);

interface Host {
  ids: number[];
  generationId: string;
  revision: number;
  /** Tool calls by row id: their tool_call_id and whether they still run. */
  calls: Map<number, { callId: string; running: boolean }>;
  /** Result rows by row id: the call they finish. */
  results: Map<number, string>;
  failForward?: boolean;
  /** A rebuild that moved every row: the host refuses a cursor from an older generation (409). */
  moved?: boolean;
  /** Reads back from a cursor fail (a dropped connection). */
  failBack?: boolean;
  /** The head session the host serves (another one after a continuation). */
  head?: string;
}

function row(host: Host, id: number) {
  const call = host.calls.get(id);
  const result = host.results.get(id);
  return {
    kind: "event" as const,
    session_id: "s",
    timestamp: new Date(Date.UTC(2026, 11, 10, 12, 0, 0) + id * 1000).toISOString(),
    event: {
      id,
      cursor: `${host.generationId}:c-${id}`,
      role: result ? "tool" : "assistant",
      content_text: `event ${id}`,
      tool_name: call || result ? "Bash" : null,
      tool_input_json: null,
      tool_output_text: result ? "done" : null,
      tool_call_id: call?.callId ?? result ?? null,
      tool_call_state: call ? (call.running ? ("running" as const) : ("completed" as const)) : null,
      timestamp: new Date(Date.UTC(2026, 11, 10, 12, 0, 0) + id * 1000).toISOString(),
    },
  };
}

function served(host: Host, ids: number[], hasMore: boolean, nextCursor: string | null): AgentSessionProjectionResponse {
  return {
    root_session_id: "s",
    focus_session_id: "s",
    head_session_id: host.head ?? "s",
    path_session_ids: ["s"],
    items: ids.map((id) => row(host, id)),
    total: host.ids.length,
    generation_id: host.generationId,
    has_more: hasMore,
    next_cursor: nextCursor,
    transcript_revision: host.revision,
  };
}

function serve(host: Host) {
  apiMocks.fetchAgentSessionProjection.mockImplementation(
    async (_session: string, options: { limit: number; anchor?: string; cursor?: string }) => {
      const at = (cursor: string) => {
        if (host.moved && !cursor.startsWith(`${host.generationId}:`)) {
          throw new ApiError({ url: "/projection", status: 409, body: { detail: { code: "stale_generation" } } });
        }
        return host.ids.indexOf(Number(cursor.split(":c-")[1]));
      };
      if (options.anchor === "tail") {
        if (options.cursor && host.failBack) throw new Error("offline");
        const before = options.cursor ? at(options.cursor) : host.ids.length;
        const from = Math.max(0, before - options.limit);
        const ids = host.ids.slice(from, before);
        return served(host, ids, from > 0, from > 0 ? `${host.generationId}:c-${ids[0]}` : null);
      }
      if (host.failForward) throw new Error("offline");
      const after = at(options.cursor!) + 1;
      const ids = host.ids.slice(after, after + options.limit);
      const more = after + options.limit < host.ids.length;
      return served(host, ids, more, more ? `${host.generationId}:c-${ids[ids.length - 1]}` : null);
    },
  );
}

let sessionCounter = 0;

/** The page as the reader left it: the tail, and `older` pages loaded above it. */
async function openTranscript(host: Host, limit: number, older: number) {
  sessionCounter += 1;
  const sessionId = `join-${sessionCounter}`;
  serve(host);
  const tail = await apiMocks.fetchAgentSessionProjection(sessionId, { limit, anchor: "tail" });
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const { result } = renderHook(() => useAgentSessionProjectionInfinite(sessionId, { limit, initialPage: tail }), {
    wrapper: ({ children }: { children: ReactNode }) => (
      <QueryClientProvider client={queryClient}>{children}</QueryClientProvider>
    ),
  });
  await waitFor(() => expect(result.current.data?.pages).toHaveLength(1));
  for (let i = 0; i < older; i += 1) {
    await act(async () => {
      await result.current.fetchPreviousPage();
    });
  }
  await waitFor(() => expect(result.current.data?.pages).toHaveLength(1 + older));
  apiMocks.fetchAgentSessionProjection.mockClear();
  const key = ["agent-session-projection-infinite", sessionId, { limit, branch_mode: "head" }];
  const data = () => queryClient.getQueryData<{ pages: AgentSessionProjectionResponse[] }>(key)!;
  const ids = () => data().pages.flatMap((page) => page.items.map((item) => item.event?.id));
  const refresh = () =>
    act(async () => {
      await refreshAgentSessionProjectionTail(queryClient, sessionId);
    });
  return { queryClient, sessionId, result, data, ids, refresh };
}

const host = (ids: number[], over: Partial<Host> = {}): Host => ({
  ids,
  generationId: "gen-1",
  revision: 1,
  calls: new Map(),
  results: new Map(),
  ...over,
});

describe("a tail read that does not overlap the held pages", () => {
  beforeEach(() => vi.clearAllMocks());

  it("keeps every page the reader loaded and fills the rows in between", async () => {
    const server = host(range(1, 40));
    const page = await openTranscript(server, 10, 2);
    expect(page.ids()).toEqual(range(11, 40));
    const loaded = page.data().pages[0];

    // 300 rows against a 200-row page on the host; here 40 against 10.
    server.ids = range(1, 80);
    server.revision = 2;
    await page.refresh();

    // Before: the page fell back to the fresh tail alone (71-80), and a reader
    // scrolled up through 11-30 lost them and landed at the tail.
    expect(page.ids()).toEqual(range(11, 80));
    expect(page.data().pages[0]).toBe(loaded);
    expect(page.data().pages.at(-1)?.transcript_revision).toBe(2);
  });

  it("keeps the rows a reader had when only the tail was held", async () => {
    const server = host(range(1, 20));
    const page = await openTranscript(server, 5, 0);
    server.ids = range(1, 40);
    await page.refresh();
    expect(page.ids()).toEqual(range(16, 40));
  });

  it("joins a gap larger than one round over the next round, never skipping rows", async () => {
    const server = host(range(1, 20));
    const page = await openTranscript(server, 5, 2);
    server.ids = range(1, 6_020);
    server.revision = 2;

    await page.refresh();
    const first = page.ids()!;
    expect(first.slice(0, 15)).toEqual(range(6, 20));
    expect(first).toEqual(range(6, first[first.length - 1]!));
    // Not caught up: the tail's revision is unknown, so the transcript lane reads again.
    expect(page.data().pages.at(-1)?.transcript_revision).toBeNull();

    await page.refresh();
    expect(page.ids()).toEqual(range(6, 6_020));
    expect(page.data().pages.at(-1)?.transcript_revision).toBe(2);
  });

  it("keeps the held pages when a read joining them fails", async () => {
    const server = host(range(1, 20));
    const page = await openTranscript(server, 5, 2);
    server.ids = range(1, 40);
    server.failForward = true;

    let ok: boolean | undefined;
    await act(async () => {
      ok = await refreshAgentSessionProjectionTail(page.queryClient, page.sessionId);
    });
    expect(ok).toBe(false);
    expect(page.ids()).toEqual(range(6, 20));
  });

  it("keeps every page through a rebuild: the same rows keep their ids and their place", async () => {
    const server = host(range(1, 20));
    const page = await openTranscript(server, 5, 2);
    const before = page.ids();
    // A host rebuild promotes a new render of the same rows, and three more arrive.
    server.generationId = "gen-2";
    server.ids = range(1, 23);
    await page.refresh();

    expect(page.ids()).toEqual(range(before![0]!, 23));
    expect(page.data().pages.at(-1)?.generation_id).toBe("gen-2");
    // Nothing was read back above the rows the reader had: the rebuild is not a new transcript.
    expect(page.data().pages[0].items[0].event?.id).toBe(before![0]);
  });

  it("joins a rebuild that moved every row by id, reading back from the fresh tail", async () => {
    const server = host(range(1, 40));
    const page = await openTranscript(server, 5, 2);
    const before = page.ids();
    // The held cursors no longer read (Cursor's store render renumbers positions); 9 rows arrive.
    server.generationId = "gen-2";
    server.moved = true;
    server.ids = range(1, 49);
    await page.refresh();

    // Read back until the oldest held row: every row on the page now has a cursor that reads.
    expect(page.ids()![0]).toBeLessThanOrEqual(before![0]!);
    expect(page.ids()).toEqual(range(page.ids()![0]!, 49));
    const cursors = page.data().pages.flatMap((p) => p.items.map((item) => String(item.event?.cursor)));
    expect(cursors.every((cursor) => cursor.startsWith("gen-2:"))).toBe(true);
  });

  it("joins a flood onto a transcript that held a single row", async () => {
    // Review of de1f5b4ea, finding 2: the forward join read after the held
    // row but never kept it, so the joined rows shared no row with the page
    // and every round repeated the same reads without landing.
    const server = host([1]);
    const page = await openTranscript(server, 5, 0);
    expect(page.ids()).toEqual([1]);
    server.ids = range(1, 40);
    server.revision = 2;

    let ok: boolean | undefined;
    await act(async () => {
      ok = await refreshAgentSessionProjectionTail(page.queryClient, page.sessionId);
    });
    expect(ok).toBe(true);
    expect(page.ids()).toEqual(range(1, 40));
    expect(page.data().pages.at(-1)?.transcript_revision).toBe(2);
  });

  it("keeps the held pages when a read back from the fresh tail fails", async () => {
    // Finding 7: a failed read while joining by id fell through to showing
    // the fresh tail alone, and the pages the reader had loaded were gone.
    const server = host(range(1, 40));
    const page = await openTranscript(server, 5, 2);
    const before = page.ids();
    server.generationId = "gen-2";
    server.moved = true;
    server.ids = range(1, 49);
    server.failBack = true;

    let ok: boolean | undefined;
    await act(async () => {
      ok = await refreshAgentSessionProjectionTail(page.queryClient, page.sessionId);
    });
    expect(ok).toBe(false);
    expect(page.ids()).toEqual(before);

    // The next round, with the connection back, joins them.
    server.failBack = false;
    await page.refresh();
    expect(page.ids()).toEqual(range(page.ids()![0]!, 49));
    expect(page.ids()![0]).toBeLessThanOrEqual(before![0]!);
  });

  it("never joins another head session's rows onto the held pages", async () => {
    // Finding 6: a continuation into another head session shares rows with
    // the held pages. A read back that ran out before the oldest held row
    // spliced the new head's rows onto the old head's pages and kept their
    // older-page cursor.
    const server = host(range(1, 20));
    const page = await openTranscript(server, 5, 2);
    expect(page.ids()).toEqual(range(6, 20));
    // The new head serves the 20 rows it continues, then 5,000 of its own:
    // five reads back reach row 16, not the oldest held row (6).
    server.head = "s2";
    server.ids = [...range(1, 20), ...range(1_001, 6_000)];
    server.revision = 2;
    await page.refresh();

    const pages = page.data().pages;
    expect(pages.every((p) => p.head_session_id === "s2")).toBe(true);
    expect(page.ids()![0]).toBe(16);
    expect(page.ids()!.at(-1)).toBe(6_000);
  });

  it("pages up past rows a rebuild moved, when the fresh tail still overlapped the held one", async () => {
    // Finding 8 (iOS, and the web the same way): a rebuild that moved the rows
    // leaves the older-page cursor held above the tail refused (409), and a
    // tail read that overlaps the held rows never reads back to renew it.
    const server = host(range(1, 40));
    const page = await openTranscript(server, 5, 2);
    expect(page.ids()).toEqual(range(26, 40));
    server.generationId = "gen-2";
    server.moved = true;
    server.ids = range(1, 42);
    server.revision = 2;
    await page.refresh();
    expect(page.ids()).toEqual(range(26, 42));

    await act(async () => {
      await page.result.current.fetchPreviousPage();
    });
    await waitFor(() => expect(page.ids()).toEqual(range(21, 42)));
  });

  it("keeps rows that slid out of the tail, up to a bound, and leaves the rest loadable", async () => {
    const server = host(range(1, 200));
    const page = await openTranscript(server, 100, 0);
    server.ids = range(1, 1_200);
    await page.refresh();
    const pages = page.data().pages;
    expect(pages).toHaveLength(2);
    expect(pages[0].items.length).toBeLessThanOrEqual(400);
    expect(page.ids()).toEqual(range(page.ids()![0]!, 1_200));
    // Scrolling up reads what was dropped.
    expect(pages[0].has_more).toBe(true);
    expect(pages[0].next_cursor).toBe(`gen-1:c-${pages[0].items[0].event?.id}`);
  });
});

describe("a tool call held above the tail window", () => {
  beforeEach(() => vi.clearAllMocks());

  const eventOf = (page: Awaited<ReturnType<typeof openTranscript>>, id: number) =>
    page.data().pages.flatMap((p) => p.items).find((item) => item.event?.id === id)?.event;

  async function longCall() {
    // Call 5 starts and runs while 55 more rows arrive; the reader loaded every page.
    const server = host(range(1, 60), { calls: new Map([[5, { callId: "call-5", running: true }]]) });
    const page = await openTranscript(server, 30, 1);
    expect(eventOf(page, 5)?.tool_call_state).toBe("running");
    return { server, page };
  }

  const finish = (server: Host) => {
    server.calls.set(5, { callId: "call-5", running: false });
    server.results.set(63, "call-5");
    server.ids = range(1, 65);
    server.revision += 1;
  };

  it("shows the call finished after a full tail read", async () => {
    const { server, page } = await longCall();
    finish(server);
    await page.refresh();
    // Before: the held copy kept tool_call_state "running", a spinner until reload.
    await waitFor(() => expect(eventOf(page, 5)?.tool_call_state).toBe("completed"));
  });

  it("shows the call finished when a delta brings its result", async () => {
    const { server, page } = await longCall();
    // A first full read starts the once-a-minute clock, so the next round is a delta.
    await page.refresh();
    expect(eventOf(page, 5)?.tool_call_state).toBe("running");
    apiMocks.fetchAgentSessionProjection.mockClear();

    finish(server);
    await page.refresh();
    const calls = apiMocks.fetchAgentSessionProjection.mock.calls.map((call) => call[1]);
    expect(calls[0]).toMatchObject({ anchor: "start" });
    await waitFor(() => expect(eventOf(page, 5)?.tool_call_state).toBe("completed"));
  });

  it("shows the call finished when the stream pushes its result", async () => {
    const { server, page } = await longCall();
    await page.refresh();
    finish(server);
    const anchor = 60;
    const pushed = { ...served(server, range(61, 65), false, null), anchor_cursor: `gen-1:c-${anchor}` };

    await act(async () => {
      expect(applyPushedProjectionDelta(page.queryClient, page.sessionId, pushed)).toBe(true);
    });
    await waitFor(() => expect(eventOf(page, 5)?.tool_call_state).toBe("completed"));
  });
});

describe("an empty held tail", () => {
  beforeEach(() => vi.clearAllMocks());

  // Dogfood 2026-12-11: a page held the header read's empty page as its
  // transcript. Every full read then threw inside the join (it indexed the
  // empty tail), the page kept the empty page, and a reload painted it again
  // from disk: "No events" on sessions with hundreds of rows.
  it("is replaced by the rows a full read brings", async () => {
    sessionCounter += 1;
    const sessionId = `empty-${sessionCounter}`;
    const server = host(range(1, 30), { revision: 7 });
    serve(server);
    const emptyHeader: AgentSessionProjectionResponse = {
      ...served(server, [], false, null),
      total: 0,
      generation_id: null,
      transcript_revision: null,
    };
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const { result } = renderHook(() => useAgentSessionProjectionInfinite(sessionId, { limit: 10, initialPage: emptyHeader }), {
      wrapper: ({ children }: { children: ReactNode }) => (
        <QueryClientProvider client={queryClient}>{children}</QueryClientProvider>
      ),
    });
    await waitFor(() => expect(result.current.data?.pages).toHaveLength(1));
    // Holding no rows vouches for no revision: the page reads on the next report.
    expect(heldTranscriptRevision(queryClient, sessionId)).toBeNull();

    let landed = false;
    await act(async () => {
      landed = await refreshAgentSessionProjectionTail(queryClient, sessionId);
    });
    expect(landed).toBe(true);
    const pages = queryClient.getQueryData<{ pages: AgentSessionProjectionResponse[] }>([
      "agent-session-projection-infinite",
      sessionId,
      { limit: 10, branch_mode: "head" },
    ])!.pages;
    // One tail read: with no held row there is nothing to join or read back to.
    expect(pages.flatMap((page) => page.items.map((item) => item.event?.id))).toEqual(range(21, 30));
    expect(pages.at(-1)?.transcript_revision).toBe(7);
    expect(apiMocks.fetchAgentSessionProjection).toHaveBeenCalledTimes(1);
  });

  it("does not drop older pages held above it", async () => {
    const server = host(range(1, 30));
    const page = await openTranscript(server, 10, 1);
    expect(page.ids()).toEqual(range(11, 30));
    const key = ["agent-session-projection-infinite", page.sessionId, { limit: 10, branch_mode: "head" }];
    page.queryClient.setQueryData<{ pages: AgentSessionProjectionResponse[]; pageParams: unknown[] }>(key, (current) => ({
      pages: [current!.pages[0], { ...current!.pages[1], items: [] }],
      pageParams: current!.pageParams,
    }));
    server.ids = range(1, 35);
    server.revision = 2;
    await page.refresh();
    expect(page.ids()).toEqual(range(11, 35));
    expect(page.data().pages.at(-1)?.transcript_revision).toBe(2);
  });
});
