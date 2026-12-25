import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { QueryClient, QueryObserver } from "@tanstack/react-query";

import type { AgentSessionWorkspaceResponse } from "@/shared/api/agents";
import {
  ROWS_PER_SESSION,
  readCachedList,
  writeCachedList,
  readCachedTranscript,
  setTranscriptCacheBackendForTests,
  setTranscriptCacheUser,
  writeCachedTranscript,
  type TranscriptCacheBackend,
} from "@/shared/api/transcriptCache";
import { agentSessionWorkspaceQueryOptions } from "@/shared/api/useAgentSessions";
import { heldTranscript, holdTranscript, syncTranscript, transcriptQuery } from "@/shared/transcript/sync";
import type { TranscriptAnswer, TranscriptAsk, TranscriptWindow } from "@/shared/transcript/window";
import { startTranscriptPersistence, type TranscriptPersistence } from "../transcriptPersistence";

const api = vi.hoisted(() => ({ fetchSessionTranscript: vi.fn() }));
vi.mock("@/shared/api/agents", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/shared/api/agents")>()),
  ...api,
}));

function memoryBackend(): TranscriptCacheBackend {
  const store = new Map<string, unknown>();
  return {
    get: async (key) => store.get(key),
    put: async (key, value) => {
      store.set(key, value);
    },
    delete: async (key) => {
      store.delete(key);
    },
    keys: async () => Array.from(store.keys()),
  };
}

const SESSION = "s1";
const workspaceKey = agentSessionWorkspaceQueryOptions(SESSION).queryKey;

const row = (n: number) => ({
  hash: String(n).padStart(8, "0"),
  item: {
    kind: "event",
    session_id: SESSION,
    timestamp: "2026-10-06T00:00:00Z",
    event: { id: `e${n}`, cursor: `c${n}`, role: "assistant", content_text: `event ${n}` },
  },
});

/** Rows `from` to `to` of the session, as held. */
function held(from: number, to: number, over: Partial<TranscriptWindow> = {}): TranscriptWindow {
  return {
    sessionId: SESSION,
    rows: Array.from({ length: to - from + 1 }, (_, at) => row(from + at)),
    start: `c${from}`,
    hasOlder: from > 1,
    total: to,
    abandonedEvents: 0,
    revision: to,
    expanded: false,
    ...over,
  } as unknown as TranscriptWindow;
}

/** The server holds rows 1 to `newest`, and answers with those from the asked start. */
function serve(newest: number) {
  api.fetchSessionTranscript.mockImplementation(async (_id: string, ask: TranscriptAsk) => {
    const from = ask.start ? Number(ask.start.slice(1)) : newest - 19;
    const window = held(from, newest);
    return {
      session_id: SESSION, rows: [...window.rows], start: window.start, has_older: window.hasOlder,
      total: newest, abandoned_events: 0, transcript_revision: newest,
    } satisfies TranscriptAnswer;
  });
}

const workspace = (label: string) =>
  ({ session: { id: SESSION, label }, thread: { sessions: [] } }) as unknown as AgentSessionWorkspaceResponse;

const ids = (window: TranscriptWindow | null | undefined) => window?.rows.map(({ item }) => item.event!.id) ?? [];

describe("transcript persistence", () => {
  let client: QueryClient;
  let persistence: TranscriptPersistence;
  const cleanups: (() => void)[] = [];

  beforeEach(async () => {
    api.fetchSessionTranscript.mockReset();
    setTranscriptCacheBackendForTests(memoryBackend());
    await setTranscriptCacheUser(1, "https://a.example");
    client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    persistence = startTranscriptPersistence(client, { writeDelayMs: 5 });
  });

  afterEach(async () => {
    cleanups.splice(0).forEach((cleanup) => cleanup());
    persistence.stop();
    client.clear();
    await setTranscriptCacheUser(null);
  });

  it("a reload paints the header from disk, then the network replaces it", async () => {
    const disk = workspace("from disk");
    await writeCachedTranscript(SESSION, "workspace", { workspace: disk, savedAt: 1 });

    let answer!: (value: AgentSessionWorkspaceResponse) => void;
    const queryFn = vi.fn(() => new Promise<AgentSessionWorkspaceResponse>((resolve) => (answer = resolve)));
    const observer = new QueryObserver(client, { queryKey: workspaceKey, queryFn, staleTime: 10_000 });
    cleanups.push(observer.subscribe(() => undefined));

    // The disk copy is on screen while the network request is still open.
    await vi.waitFor(() =>
      expect(client.getQueryData<AgentSessionWorkspaceResponse>(workspaceKey)?.session).toEqual(disk.session),
    );
    expect(queryFn).toHaveBeenCalledTimes(1);

    const network = workspace("from network");
    answer(network);
    // Structural sharing keeps unchanged subtrees, so compare by value.
    await vi.waitFor(() => expect(client.getQueryData(workspaceKey)).toEqual(network));
    // And the network copy is what gets written back.
    await vi.waitFor(async () =>
      expect((await readCachedTranscript<{ workspace: AgentSessionWorkspaceResponse }>(SESSION, "workspace"))?.workspace.session).toEqual(
        network.session,
      ),
    );
  });

  it("a reload paints the rows from disk, marked as such, and asks for what changed since", async () => {
    await writeCachedTranscript(SESSION, "transcript", held(41, 100));
    let release!: () => void;
    const open = new Promise<void>((resolve) => (release = resolve));
    serve(101);
    const answer = api.fetchSessionTranscript.getMockImplementation()!;
    api.fetchSessionTranscript.mockImplementation(async (...args) => {
      await open;
      return answer(...args);
    });
    const observer = new QueryObserver(client, transcriptQuery(client, SESSION));
    cleanups.push(observer.subscribe(() => undefined));

    await vi.waitFor(() => expect(heldTranscript(client, SESSION)?.saved).toBe(true));
    expect(ids(heldTranscript(client, SESSION))).toHaveLength(60);
    // What the open page does on mount.
    const synced = syncTranscript(client, SESSION);
    release();
    await synced;

    expect(api.fetchSessionTranscript).toHaveBeenLastCalledWith(SESSION, expect.objectContaining({ start: expect.any(String), have: expect.any(String) }));
    expect(heldTranscript(client, SESSION)?.saved).toBeUndefined();
    expect(ids(heldTranscript(client, SESSION)).at(-1)).toBe("e101");
    // And the answer is what gets written back.
    await vi.waitFor(async () => expect(ids(await readCachedTranscript<TranscriptWindow>(SESSION, "transcript")).at(-1)).toBe("e101"));
  });

  it("a network answer is never replaced by the disk copy", async () => {
    await writeCachedTranscript(SESSION, "workspace", { workspace: workspace("disk"), savedAt: 1 });
    await writeCachedTranscript(SESSION, "transcript", held(41, 100));
    const header = workspace("network");
    const rows = held(82, 101);
    client.setQueryData(workspaceKey, header);
    holdTranscript(client, SESSION, "head", rows);
    await persistence.paintRecentSessions();
    expect(client.getQueryData(workspaceKey)).toBe(header);
    expect(heldTranscript(client, SESSION)).toBe(rows);
  });

  it("a disk copy is not written back as if the server had answered", async () => {
    holdTranscript(client, SESSION, "head", held(1, 20, { saved: true }));
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(await readCachedTranscript(SESSION, "transcript")).toBeNull();
  });

  it("keeps the newest rows of a long window, starting where the server can be asked from", async () => {
    holdTranscript(client, SESSION, "head", held(1, ROWS_PER_SESSION + 50, { expanded: true }));
    await vi.waitFor(async () => {
      const stored = await readCachedTranscript<TranscriptWindow>(SESSION, "transcript");
      expect(ids(stored)).toHaveLength(ROWS_PER_SESSION);
      expect(stored).toMatchObject({ start: "c51", hasOlder: true });
    });
  });

  it("restores the tool bodies the user had opened", async () => {
    const response = { events: [{ cursor: "c5", tool_output_text: "full output" }], missing: [] };
    await writeCachedTranscript(SESSION, "bodies", { entries: [{ cursors: ["c5"], response }] });
    serve(100);
    const observer = new QueryObserver(client, transcriptQuery(client, SESSION));
    cleanups.push(observer.subscribe(() => undefined));

    await vi.waitFor(() => expect(client.getQueryData(["agent-session-event-bodies", SESSION, ["c5"]])).toEqual(response));
  });

  it("a background follower's pin does not bring tool bodies back", async () => {
    const response = { events: [{ cursor: "c5", tool_output_text: "full output" }], missing: [] };
    await writeCachedTranscript(SESSION, "bodies", { entries: [{ cursors: ["c5"], response }] });
    const pin = new QueryObserver(client, { ...transcriptQuery(client, SESSION), enabled: false });
    cleanups.push(pin.subscribe(() => undefined));
    holdTranscript(client, SESSION, "head", held(81, 100));
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(client.getQueryData(["agent-session-event-bodies", SESSION, ["c5"]])).toBeUndefined();
  });

  it("works from the network alone when IndexedDB is unavailable", async () => {
    setTranscriptCacheBackendForTests(null);
    const network = workspace("network");
    const observer = new QueryObserver(client, { queryKey: workspaceKey, queryFn: async () => network });
    cleanups.push(observer.subscribe(() => undefined));
    await vi.waitFor(() => expect(client.getQueryData(workspaceKey)).toBe(network));
    await expect(persistence.paintRecentSessions()).resolves.toBeUndefined();
  });

  describe("last session list", () => {
    const listKey = ["agent-sessions", { limit: 50 }] as const;
    const list = (label: string) => ({ sessions: [{ thread_id: label }], total: 1 }) as never;

    it("paints the saved list on a reload while the read is still open, then the network replaces it", async () => {
      await writeCachedList(JSON.stringify({ limit: 50 }), list("from disk"));
      let answer!: (value: unknown) => void;
      const queryFn = vi.fn(() => new Promise((resolve) => (answer = resolve)));
      const observer = new QueryObserver(client, { queryKey: listKey, queryFn, staleTime: 30_000 });
      cleanups.push(observer.subscribe(() => undefined));

      await vi.waitFor(() =>
        expect(client.getQueryData<{ sessions: { thread_id: string }[] }>(listKey)?.sessions[0].thread_id).toBe("from disk"),
      );
      answer(list("from network"));
      await vi.waitFor(() =>
        expect(client.getQueryData<{ sessions: { thread_id: string }[] }>(listKey)?.sessions[0].thread_id).toBe("from network"),
      );
    });

    it("writes a network list back, capped, and never a search result", async () => {
      const many = { sessions: Array.from({ length: 150 }, (_, n) => ({ thread_id: `t${n}` })), total: 150 };
      await client.fetchQuery({ queryKey: listKey, queryFn: async () => many });
      await vi.waitFor(async () => {
        const record = await readCachedList<{ sessions: unknown[] }>(JSON.stringify({ limit: 50 }));
        expect(record?.value.sessions).toHaveLength(100);
      });

      const searchKey = ["agent-sessions", { limit: 50, query: "auth" }] as const;
      await client.fetchQuery({ queryKey: searchKey, queryFn: async () => many });
      await new Promise((resolve) => setTimeout(resolve, 30));
      expect(await readCachedList(JSON.stringify({ limit: 50, query: "auth" }))).toBeNull();
    });

    it("is gone after sign-out", async () => {
      await writeCachedList(JSON.stringify({ limit: 50 }), list("x"));
      const { wipeTranscriptCache } = await import("@/shared/api/transcriptCache");
      await wipeTranscriptCache();
      await setTranscriptCacheUser(1, "https://a.example");
      expect(await readCachedList(JSON.stringify({ limit: 50 }))).toBeNull();
    });

    it("is not readable by another account", async () => {
      await writeCachedList(JSON.stringify({ limit: 50 }), list("mine"));
      await setTranscriptCacheUser(2, "https://a.example");
      expect(await readCachedList(JSON.stringify({ limit: 50 }))).toBeNull();
    });
  });
});
