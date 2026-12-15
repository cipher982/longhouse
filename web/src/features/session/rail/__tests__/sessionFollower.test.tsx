import { QueryClient, QueryClientProvider, type InfiniteData } from "@tanstack/react-query";
import { act, render, renderHook } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type {
  AgentSessionProjectionResponse,
  AgentSessionWorkspaceResponse,
  TimelineSessionsListResponse,
} from "@/shared/api/agents";
import { makeSessionStateFacts } from "@/shared/test/sessionState";

const api = vi.hoisted(() => ({
  fetchAgentSessionProjection: vi.fn(),
  fetchAgentSessionWorkspace: vi.fn(),
}));
vi.mock("@/shared/api/agents", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/shared/api/agents")>()),
  ...api,
}));

import { useAgentSessionProjectionInfinite } from "@/shared/api/useAgentSessions";
import { FOLLOW_COUNT, FOLLOW_MIN_GAP_MS, sessionFollower } from "../sessionFollower";
import { useSessionFollow } from "../useSessionFollow";

type Pages = InfiniteData<AgentSessionProjectionResponse>;
const LIST_KEY = ["agent-sessions", { limit: 50 }] as const;
const pagesKey = (id: string) => ["agent-session-projection-infinite", id, { limit: 200, branch_mode: "head" }];

/** A transcript page of `count` rows; row n has cursor `c<n>` and text `row <n>`. */
function page(id: string, count: number, revision: number): AgentSessionProjectionResponse {
  return {
    generation_id: "g1",
    head_session_id: id,
    root_session_id: id,
    focus_session_id: id,
    path_session_ids: [id],
    has_more: false,
    next_cursor: null,
    total: count,
    abandoned_events: 0,
    transcript_revision: revision,
    items: Array.from({ length: count }, (_, i) => ({
      kind: "event",
      session_id: id,
      timestamp: new Date(Date.UTC(2026, 11, 10, 12, 0, i)).toISOString(),
      event: { id: i + 1, cursor: `c${i + 1}`, role: "assistant", content_text: `row ${i + 1}` },
    })),
  } as unknown as AgentSessionProjectionResponse;
}

function card(id: string, revision: number) {
  const facts = makeSessionStateFacts();
  return {
    thread_id: id,
    timeline_anchor_at: null,
    head: { id, session_state: { ...facts, transcript: { ...facts.transcript, transcript_revision: revision } } },
    continuation_count: 0,
    started_origin_label: null,
    head_origin_label: null,
  };
}

function setListed(queryClient: QueryClient, revisions: Record<string, number>) {
  queryClient.setQueryData<TimelineSessionsListResponse>(LIST_KEY, {
    sessions: Object.entries(revisions).map(([id, revision]) => card(id, revision)),
    total: Object.keys(revisions).length,
    has_real_sessions: true,
  } as unknown as TimelineSessionsListResponse);
}

function holdPages(queryClient: QueryClient, id: string, rows: number, revision: number) {
  queryClient.setQueryData<Pages>(pagesKey(id), { pages: [page(id, rows, revision)], pageParams: [{ anchor: "tail" }] });
}

const heldRows = (queryClient: QueryClient, id: string) =>
  queryClient.getQueryData<Pages>(pagesKey(id))?.pages.at(-1)?.items.length ?? 0;

/** The server's transcript for each session: a tail read returns `rows` rows at `revision`. */
const server = new Map<string, { rows: number; revision: number }>();

async function settle(ms = 100) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

function follow(queryClient: QueryClient, ids: string[], active: string | null = null) {
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={queryClient}>{children}</QueryClientProvider>
  );
  return renderHook(({ list, open }) => useSessionFollow(list, open), {
    wrapper,
    initialProps: { list: ids, open: active },
  });
}

beforeEach(() => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  server.clear();
  api.fetchAgentSessionProjection.mockReset();
  api.fetchAgentSessionWorkspace.mockReset();
  api.fetchAgentSessionProjection.mockImplementation(async (id: string, options: { anchor?: string; cursor?: string }) => {
    const { rows, revision } = server.get(id) ?? { rows: 0, revision: 0 };
    const full = page(id, rows, revision);
    if (options.anchor === "tail") return full;
    // A delta: rows after the cursor.
    const from = full.items.findIndex((item) => item.event?.cursor === options.cursor);
    return { ...full, items: full.items.slice(from + 1) };
  });
  api.fetchAgentSessionWorkspace.mockImplementation(async (id: string) => {
    const { rows, revision } = server.get(id) ?? { rows: 0, revision: 0 };
    return {
      session: { id },
      transcript_revision: revision,
      projection: rows ? page(id, rows, revision) : null,
    } as unknown as AgentSessionWorkspaceResponse;
  });
});

afterEach(() => {
  vi.useRealTimers();
});

describe("session follower", () => {
  it("catches a session up in the background, so switching back paints it as it is now", async () => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    // A was open at 30 rows (revision 5); the user is now on B.
    server.set("a", { rows: 30, revision: 5 });
    holdPages(queryClient, "a", 30, 5);
    setListed(queryClient, { a: 5, b: 1 });
    const followed = follow(queryClient, ["a", "b"], "b");
    await settle(2_000);
    const readsBefore = api.fetchAgentSessionProjection.mock.calls.length;

    // A keeps working while B is open: the list reports revision 7.
    server.set("a", { rows: 34, revision: 7 });
    act(() => setListed(queryClient, { a: 7, b: 1 }));
    await settle(2_000);
    expect(heldRows(queryClient, "a")).toBe(34);
    expect(api.fetchAgentSessionProjection.mock.calls.length).toBeGreaterThan(readsBefore);

    // Switch back to A: the first frame the page renders is already current,
    // and the page reads nothing to get there.
    followed.rerender({ list: ["a", "b"], open: "a" });
    const readsAtSwitch = api.fetchAgentSessionProjection.mock.calls.length;
    const frames: number[] = [];
    function Transcript() {
      const { data } = useAgentSessionProjectionInfinite("a", { limit: 200, branch_mode: "head" });
      frames.push(data?.pages.at(-1)?.items.length ?? 0);
      return null;
    }
    render(
      <QueryClientProvider client={queryClient}>
        <Transcript />
      </QueryClientProvider>,
    );
    await settle(1_000);
    expect(frames.length).toBeGreaterThan(0);
    expect(new Set(frames)).toEqual(new Set([34]));
    expect(api.fetchAgentSessionProjection.mock.calls.length).toBe(readsAtSwitch);
  });

  it("reads nothing while the listed revision stands still", async () => {
    const queryClient = new QueryClient();
    server.set("a", { rows: 30, revision: 5 });
    holdPages(queryClient, "a", 30, 5);
    setListed(queryClient, { a: 5 });
    follow(queryClient, ["a"]);
    await settle(2_000);
    const reads = api.fetchAgentSessionProjection.mock.calls.length;
    expect(reads).toBe(1); // the first look, to learn where it stands
    act(() => setListed(queryClient, { a: 5 }));
    await settle(10_000);
    expect(api.fetchAgentSessionProjection.mock.calls.length).toBe(reads);
  });

  it("folds a burst of writes into one read per gap", async () => {
    const queryClient = new QueryClient();
    server.set("a", { rows: 30, revision: 5 });
    holdPages(queryClient, "a", 30, 5);
    setListed(queryClient, { a: 5 });
    follow(queryClient, ["a"]);
    await settle(2_000);
    const reads = api.fetchAgentSessionProjection.mock.calls.length;
    for (let revision = 6; revision <= 15; revision += 1) {
      server.set("a", { rows: 25 + revision, revision });
      act(() => setListed(queryClient, { a: revision }));
      await settle(50);
    }
    await settle(2 * FOLLOW_MIN_GAP_MS);
    // Ten list frames in half a second: at most one read per gap, and the
    // last one lands on the newest rows.
    expect(api.fetchAgentSessionProjection.mock.calls.length - reads).toBeLessThanOrEqual(2);
    expect(heldRows(queryClient, "a")).toBe(40);
  });

  it("never reads the open session; after it closes, reads it only when it writes again", async () => {
    const queryClient = new QueryClient();
    server.set("a", { rows: 30, revision: 5 });
    holdPages(queryClient, "a", 30, 5);
    setListed(queryClient, { a: 5 });
    const followed = follow(queryClient, ["a"], "a");
    server.set("a", { rows: 32, revision: 6 });
    act(() => setListed(queryClient, { a: 6 }));
    await settle(3_000);
    expect(api.fetchAgentSessionProjection).not.toHaveBeenCalled();
    expect(api.fetchAgentSessionWorkspace).not.toHaveBeenCalled();
    // Its page kept it current while open (here, by hand): closing it costs no read.
    act(() => holdPages(queryClient, "a", 32, 6));
    followed.rerender({ list: ["a"], open: null });
    await settle(3_000);
    expect(api.fetchAgentSessionProjection).not.toHaveBeenCalled();
    server.set("a", { rows: 33, revision: 7 });
    act(() => setListed(queryClient, { a: 7 }));
    await settle(2_000);
    expect(heldRows(queryClient, "a")).toBe(33);
  });

  it("serves the third session even when both slow reads are due again", async () => {
    const client = new QueryClient();
    setListed(client, { a: 1, b: 1, c: 1 });
    api.fetchAgentSessionWorkspace.mockImplementation(async (id: string) => {
      await new Promise((resolve) => setTimeout(resolve, 1500));
      return { projection: page(id, 3, 1) };
    });
    follow(client, ["a", "b", "c"]);
    await settle(1100);
    act(() => setListed(client, { a: 2, b: 2, c: 1 }));
    await settle(1000);
    expect(api.fetchAgentSessionWorkspace.mock.calls[2]?.[0]).toBe("c");
    await settle(4000);
  });

  it("warms unheld sessions in list order, two at a time, up to the follow count", async () => {
    const queryClient = new QueryClient();
    const ids = Array.from({ length: FOLLOW_COUNT + 5 }, (_, i) => `s${i}`);
    for (const id of ids) server.set(id, { rows: 3, revision: 1 });
    setListed(queryClient, Object.fromEntries(ids.map((id) => [id, 1])));
    let inFlight = 0;
    let peak = 0;
    api.fetchAgentSessionWorkspace.mockImplementation(async (id: string) => {
      inFlight += 1;
      peak = Math.max(peak, inFlight);
      await new Promise((resolve) => setTimeout(resolve, 20));
      inFlight -= 1;
      return { session: { id }, transcript_revision: 1, projection: page(id, 3, 1) } as unknown as AgentSessionWorkspaceResponse;
    });
    follow(queryClient, ids);
    await settle(5_000);
    expect(api.fetchAgentSessionWorkspace.mock.calls.map(([id]) => id)).toEqual(ids.slice(0, FOLLOW_COUNT));
    expect(peak).toBeLessThanOrEqual(2);
    expect(heldRows(queryClient, "s0")).toBe(3);
  });

  it("keeps followed transcripts cached past the idle expiry, and lets go when unfollowed", async () => {
    const queryClient = new QueryClient();
    server.set("a", { rows: 3, revision: 1 });
    setListed(queryClient, { a: 1 });
    const followed = follow(queryClient, ["a"]);
    await settle(2_000);
    await settle(6 * 60_000);
    expect(heldRows(queryClient, "a")).toBe(3);
    followed.rerender({ list: [], open: null });
    await settle(6 * 60_000);
    expect(queryClient.getQueryData(pagesKey("a"))).toBeUndefined();
  });

  it("reads nothing while the tab is hidden, and catches up when shown", async () => {
    Object.defineProperty(document, "hidden", { value: true, configurable: true });
    try {
      const queryClient = new QueryClient();
      server.set("a", { rows: 3, revision: 1 });
      setListed(queryClient, { a: 1 });
      follow(queryClient, ["a"]);
      await settle(5_000);
      expect(api.fetchAgentSessionWorkspace).not.toHaveBeenCalled();
      Object.defineProperty(document, "hidden", { value: false, configurable: true });
      act(() => {
        document.dispatchEvent(new Event("visibilitychange"));
      });
      await settle(2_000);
      expect(heldRows(queryClient, "a")).toBe(3);
    } finally {
      delete (document as { hidden?: boolean }).hidden;
    }
  });

  it("refreshes the held session header with the rows, without its transcript page", async () => {
    const queryClient = new QueryClient();
    server.set("a", { rows: 30, revision: 5 });
    holdPages(queryClient, "a", 30, 5);
    queryClient.setQueryData(["agent-session-workspace", "a", { limit: 200, branch_mode: "head" }], {
      session: { id: "a", label: "stale" },
      transcript_revision: 5,
      projection: page("a", 30, 5),
    });
    setListed(queryClient, { a: 5 });
    follow(queryClient, ["a"]);
    await settle(2_000);
    server.set("a", { rows: 31, revision: 6 });
    act(() => setListed(queryClient, { a: 6 }));
    await settle(2_000);
    const headerReads = api.fetchAgentSessionWorkspace.mock.calls.filter(([id]) => id === "a");
    expect(headerReads.length).toBeGreaterThan(0);
    for (const [, options] of headerReads) expect(options).toMatchObject({ include_projection: false });
    const held = queryClient.getQueryData<AgentSessionWorkspaceResponse>([
      "agent-session-workspace",
      "a",
      { limit: 200, branch_mode: "head" },
    ]);
    expect(held?.transcript_revision).toBe(6);
  });

  it("a session read during a long backoff elsewhere is not held behind it", async () => {
    const queryClient = new QueryClient();
    server.set("a", { rows: 30, revision: 5 });
    holdPages(queryClient, "a", 30, 5);
    setListed(queryClient, { a: 5, broken: 1 });
    holdPages(queryClient, "broken", 3, 1);
    const real = api.fetchAgentSessionProjection.getMockImplementation()!;
    api.fetchAgentSessionProjection.mockImplementation(async (id: string, options: { anchor?: string; cursor?: string }) => {
      if (id === "broken") throw new Error("down");
      return real(id, options);
    });
    follow(queryClient, ["broken", "a"]);
    // Several failures push "broken" toward the 30 s backoff.
    await settle(20_000);
    server.set("a", { rows: 31, revision: 6 });
    act(() => setListed(queryClient, { a: 6, broken: 1 }));
    await settle(500);
    server.set("a", { rows: 32, revision: 7 });
    act(() => setListed(queryClient, { a: 7, broken: 1 }));
    await settle(2_500);
    expect(heldRows(queryClient, "a")).toBe(32);
  });

  it("hands what it holds from one list to the next without reading it again", async () => {
    const queryClient = new QueryClient();
    for (const id of ["a", "b"]) {
      server.set(id, { rows: 3, revision: 1 });
    }
    setListed(queryClient, { a: 1, b: 1 });
    const timeline = follow(queryClient, ["a", "b"]);
    await settle(3_000);
    const reads = api.fetchAgentSessionWorkspace.mock.calls.length + api.fetchAgentSessionProjection.mock.calls.length;
    // Opening a session unmounts the Timeline's list, then mounts the rail's
    // once the session page's code has loaded.
    timeline.unmount();
    await settle(1_000);
    follow(queryClient, ["a", "b"], "a");
    await settle(3_000);
    expect(api.fetchAgentSessionWorkspace.mock.calls.length + api.fetchAgentSessionProjection.mock.calls.length).toBe(reads);
  });

  it("holds what it follows while the next list is still loading", async () => {
    const queryClient = new QueryClient();
    for (const id of ["a", "b", "c"]) server.set(id, { rows: 3, revision: 1 });
    setListed(queryClient, { a: 1, b: 1, c: 1 });
    const timeline = follow(queryClient, ["a", "b", "c"]);
    await settle(3_000);
    const reads = api.fetchAgentSessionWorkspace.mock.calls.length + api.fetchAgentSessionProjection.mock.calls.length;
    // The session page's rail lists only the open session until its list arrives.
    timeline.unmount();
    const rail = follow(queryClient, ["a"], "a");
    await settle(2_000);
    rail.rerender({ list: ["a", "b", "c"], open: "a" });
    await settle(3_000);
    expect(api.fetchAgentSessionWorkspace.mock.calls.length + api.fetchAgentSessionProjection.mock.calls.length).toBe(reads);
  });

  it("forgets a session that leaves the list, so it is warmed again when it returns", async () => {
    const queryClient = new QueryClient();
    server.set("a", { rows: 3, revision: 1 });
    server.set("b", { rows: 3, revision: 1 });
    setListed(queryClient, { a: 1, b: 1 });
    const followed = follow(queryClient, ["a", "b"]);
    await settle(3_000);
    followed.rerender({ list: ["b"], open: null });
    await settle(6 * 60_000);
    expect(queryClient.getQueryData(pagesKey("a"))).toBeUndefined();
    const warmsBefore = api.fetchAgentSessionWorkspace.mock.calls.filter(([id]) => id === "a").length;
    followed.rerender({ list: ["a", "b"], open: null });
    await settle(3_000);
    expect(api.fetchAgentSessionWorkspace.mock.calls.filter(([id]) => id === "a").length).toBe(warmsBefore + 1);
    expect(heldRows(queryClient, "a")).toBe(3);
  });

  it("keeps following the list while a search shows its results instead", async () => {
    const queryClient = new QueryClient();
    for (const id of ["a", "hit"]) server.set(id, { rows: 3, revision: 1 });
    setListed(queryClient, { a: 1, hit: 1 });
    const wrapper = ({ children }: { children: ReactNode }) => (
      <QueryClientProvider client={queryClient}>{children}</QueryClientProvider>
    );
    const view = renderHook(({ list, hold }) => useSessionFollow(list, null, { hold }), {
      wrapper,
      initialProps: { list: ["a"], hold: false },
    });
    await settle(3_000);
    view.rerender({ list: ["hit"], hold: true });
    await settle(3_000);
    expect(api.fetchAgentSessionWorkspace.mock.calls.map(([id]) => id)).not.toContain("hit");
    expect(heldRows(queryClient, "a")).toBe(3);
  });

  it("retries a read that landed on an older snapshot than the list reported", async () => {
    const queryClient = new QueryClient();
    server.set("a", { rows: 30, revision: 5 });
    holdPages(queryClient, "a", 30, 5);
    setListed(queryClient, { a: 5 });
    follow(queryClient, ["a"]);
    await settle(2_000);
    // The list reports revision 7, but the transcript read still serves 6:
    // the turn's last write, after which the session goes quiet.
    server.set("a", { rows: 32, revision: 6 });
    act(() => setListed(queryClient, { a: 7 }));
    await settle(1_500);
    expect(heldRows(queryClient, "a")).toBe(32);
    server.set("a", { rows: 33, revision: 7 });
    await settle(10_000);
    expect(heldRows(queryClient, "a")).toBe(33);
  });

  it("does not count the open session against the follow count", async () => {
    const queryClient = new QueryClient();
    const ids = Array.from({ length: FOLLOW_COUNT + 1 }, (_, i) => `s${i}`);
    for (const id of ids) server.set(id, { rows: 3, revision: 1 });
    setListed(queryClient, Object.fromEntries(ids.map((id) => [id, 1])));
    follow(queryClient, ids, "s0");
    await settle(5_000);
    expect(api.fetchAgentSessionWorkspace.mock.calls.map(([id]) => id)).toEqual(ids.slice(1));
  });

  it("holds a session again after it closes, past the idle expiry", async () => {
    const queryClient = new QueryClient();
    server.set("a", { rows: 3, revision: 1 });
    setListed(queryClient, { a: 1 });
    const followed = follow(queryClient, ["a"]);
    await settle(2_000);
    followed.rerender({ list: ["a"], open: "a" });
    await settle(1_000);
    followed.rerender({ list: ["a"], open: null });
    await settle(6 * 60_000);
    expect(heldRows(queryClient, "a")).toBe(3);
  });

  it("reads a session that closed before its page caught up", async () => {
    const queryClient = new QueryClient();
    server.set("a", { rows: 30, revision: 5 });
    holdPages(queryClient, "a", 30, 5);
    setListed(queryClient, { a: 5 });
    const followed = follow(queryClient, ["a"], "a");
    // A wrote while open; the user left before the page read it.
    server.set("a", { rows: 31, revision: 6 });
    act(() => setListed(queryClient, { a: 6 }));
    followed.rerender({ list: ["a"], open: null });
    await settle(2_000);
    expect(heldRows(queryClient, "a")).toBe(31);
  });

  it("warms from the network, never from a cached copy of the session", async () => {
    const queryClient = new QueryClient();
    // A hover prefetch a moment ago, before the session's first rows.
    queryClient.setQueryData(["agent-session-workspace", "a", { limit: 200, branch_mode: "head" }], {
      session: { id: "a" },
      transcript_revision: 0,
      projection: null,
    });
    server.set("a", { rows: 2, revision: 1 });
    setListed(queryClient, { a: 1 });
    follow(queryClient, ["a"]);
    await settle(2_000);
    expect(heldRows(queryClient, "a")).toBe(2);
  });

  it("starts no reads while no list is mounted", async () => {
    const queryClient = new QueryClient();
    const ids = ["a", "b", "c", "d"];
    for (const id of ids) server.set(id, { rows: 3, revision: 1 });
    setListed(queryClient, Object.fromEntries(ids.map((id) => [id, 1])));
    api.fetchAgentSessionWorkspace.mockImplementation(async (id: string) => {
      await new Promise((resolve) => setTimeout(resolve, 200));
      return { session: { id }, transcript_revision: 1, projection: page(id, 3, 1) } as unknown as AgentSessionWorkspaceResponse;
    });
    const followed = follow(queryClient, ids);
    await settle(100);
    const started = api.fetchAgentSessionWorkspace.mock.calls.length;
    expect(started).toBeGreaterThan(0);
    followed.unmount();
    await settle(3_000);
    expect(api.fetchAgentSessionWorkspace.mock.calls.length).toBe(started);
  });

  it("is one follower per client: two lists do not read a session twice", async () => {
    const queryClient = new QueryClient();
    server.set("a", { rows: 3, revision: 1 });
    setListed(queryClient, { a: 1 });
    follow(queryClient, ["a"]);
    follow(queryClient, ["a"]);
    await settle(3_000);
    expect(api.fetchAgentSessionWorkspace).toHaveBeenCalledTimes(1);
    expect(sessionFollower(queryClient)).toBe(sessionFollower(queryClient));
  });
});
