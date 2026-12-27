import { act, renderHook, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useSessionWorkspace } from "../useSessionWorkspace";
import { makeSessionStateFacts } from "@/shared/test/sessionState";

const agentSessionMocks = vi.hoisted(() => ({
  useAgentSessionWorkspace: vi.fn(),
}));
const syncMocks = vi.hoisted(() => {
  const follower = { changed: vi.fn<(change?: { revision?: number | null; shown?: () => void }) => void>(), stop: vi.fn() };
  return {
    follower,
    /** What useQuery returns for the transcript, and what is held. */
    query: { data: undefined, isLoading: false, isFetching: false, error: null } as Record<string, unknown>,
    transcriptQuery: vi.fn((_client: unknown, sessionId: string, branchMode: string) => ({
      queryKey: ["session-transcript", sessionId, branchMode],
    })),
    heldTranscript: vi.fn((): unknown => undefined),
    syncTranscript: vi.fn((..._args: unknown[]) => Promise.resolve({ rows: [] as unknown[] })),
    followTranscript: vi.fn(() => follower),
  };
});
const visibilityMocks = vi.hoisted(() => ({
  useDocumentVisible: vi.fn(),
}));
const streamMocks = vi.hoisted(() => ({
  connectSessionWorkspaceStream: vi.fn(() => vi.fn()),
}));
const queryClientMocks = vi.hoisted(() => ({
  getQueriesData: vi.fn<() => unknown[]>(() => []),
  invalidateQueries: vi.fn(),
  setQueriesData: vi.fn(),
  getQueryData: vi.fn(() => undefined),
  isFetching: vi.fn<({ queryKey }: { queryKey: readonly string[] }) => number>(() => 0),
  getQueryCache: vi.fn(
    (): { subscribe: (listener: () => void) => () => void } => ({ subscribe: () => () => {} }),
  ),
}));
const renderBeaconMocks = vi.hoisted(() => ({
  emitRenderBeacon: vi.fn(),
  emitStateRenderBeacon: vi.fn(),
  recordServerClockSkew: vi.fn(),
}));

vi.mock("@/shared/api/useAgentSessions", () => agentSessionMocks);
vi.mock("@/shared/transcript/sync", () => syncMocks);
vi.mock("@/shared/hooks/useDocumentVisible", () => visibilityMocks);
vi.mock("@/shared/api/agents", () => streamMocks);
vi.mock("../renderBeacon", () => renderBeaconMocks);
vi.mock("@tanstack/react-query", () => ({
  useQueryClient: () => queryClientMocks,
  // The hook also fetches this session's worker transcripts. They are optional
  // context, so the mock reports none rather than modelling a second fetch.
  useQuery: ({ queryKey }: { queryKey: readonly unknown[] }) =>
    queryKey[0] === "session-transcript" ? syncMocks.query : { data: undefined, isLoading: false, error: null },
}));

const baseSession = {
  id: "session-1",
  thread_head_session_id: "session-1",
  provider: "claude",
  project: "session-workspace-test",
  session_state: makeSessionStateFacts(),
  runtime_display: {
    truth_tier: "none",
    signal_tier: "none",
    state: null,
    tone: "inactive",
    headline: "Inactive",
    detail: null,
    phase_label: "Inactive",
    compact_tool_label: null,
    is_live: false,
    is_executing: false,
    needs_attention: false,
    is_idle: true,
    is_stalled: false,
    is_managed_local_truth: false,
    has_signal: false,
    control_path: "unmanaged",
    activity_recency: "stale",
    lifecycle: "open",
    host_state: null,
    terminal_reason: null,
  },
};

function makeEvents(count: number) {
  const startedAt = Date.parse("2026-03-14T12:00:00.000Z");
  return Array.from({ length: count }, (_, index) => ({
    id: index + 1,
    role: index % 2 === 0 ? "user" : "assistant",
    timestamp: new Date(startedAt + index * 1_000).toISOString(),
    content_text: `Session event ${index + 1}`,
    tool_name: null,
    tool_call_id: null,
    tool_input_json: null,
    tool_output_text: null,
    in_active_context: true,
  }));
}

function seedHookMocks(eventCount: number = 80, sessionOverrides: Record<string, unknown> = {}) {
  const events = makeEvents(eventCount);
  const session = { ...baseSession, ...sessionOverrides };
  agentSessionMocks.useAgentSessionWorkspace.mockReturnValue({
    data: {
      session,
      thread: {
        sessions: [session],
        head_session_id: baseSession.id,
        root_session_id: baseSession.id,
      },
      workspace_revision: {
        latest_event_id: events.at(-1)?.id ?? 0,
        runtime_version_sum: 0,
        pause_request_count: 0,
        managed_control_count: 0,
        thread_session_count: 1,
        fingerprint: "sha256:workspace",
      },
    },
    isLoading: false,
    error: null,
  });
  holdRows(events.map((event) => ({ kind: "event", session_id: baseSession.id, timestamp: event.timestamp, event })));
}

/** The window the page holds. */
function holdRows(items: unknown[], over: Record<string, unknown> = {}) {
  const window = {
    sessionId: baseSession.id, rows: items.map((item, at) => ({ hash: `${at}`, item })), start: "c-1",
    hasOlder: false, total: items.length, abandonedEvents: 0, revision: 10, expanded: false, ...over,
  };
  syncMocks.query = { data: window, isLoading: false, isFetching: false, error: null };
  syncMocks.heldTranscript.mockReturnValue(window);
}

describe("useSessionWorkspace", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    document.body.innerHTML = "";
    visibilityMocks.useDocumentVisible.mockReturnValue(true);
    seedHookMocks();
  });

  it("renders a fresh server transcript preview as a synthetic assistant event", () => {
    seedHookMocks(1, {
      transcript_preview: {
        event_id: 99,
        text: "Live preview text before durable transcript arrives",
        event_origin: "live_provisional",
        timestamp: "2026-03-14T12:00:05.000Z",
        is_provisional: true,
        is_complete: false,
        content_cursor: "cursor-99",
        is_stale: false,
        stale_reason: null,
      },
    });

    const { result } = renderHook(() => useSessionWorkspace(baseSession.id));

    expect(result.current.events.map((event) => event.content_text)).toContain(
      "Live preview text before durable transcript arrives",
    );
    expect(result.current.items.at(-1)).toMatchObject({
      kind: "message",
      event: {
        id: "synthetic:live-reply:2026-03-14T12:00:05.000Z:99",
        role: "assistant",
        event_origin: "live_provisional",
      },
    });
  });

  it("keeps action rows distinct when projection pages share timestamps", () => {
    seedHookMocks(0);
    const actionItems = ["action:interrupt-1", "action:interrupt-2"].map((id) => ({
      kind: "action",
      session_id: baseSession.id,
      timestamp: "2026-03-14T12:00:00.000Z",
      action: {
        id,
        kind: "turn_interrupted",
        provider: "codex",
        source: "user",
        provider_reason: "interrupted",
        event_id: null,
      },
    }));
    holdRows(actionItems);

    const { result } = renderHook(() => useSessionWorkspace(baseSession.id));

    expect(result.current.items.map((item) => (item.kind === "action" ? item.action.key : item.kind))).toEqual([
      "action:interrupt-1",
      "action:interrupt-2",
    ]);
    expect(result.current.loadedEntryCount).toBe(2);
  });

  it("never folds rows whose served ids differ, even when their engine ids match", () => {
    // An Antigravity parent and two workers shipped into it all mint
    // `antigravity-step-0-user`; the server names the workers' sources, so
    // each prompt is its own row.
    seedHookMocks(0);
    const prompt = (id: string, second: number, text: string) => ({
      kind: "event",
      session_id: baseSession.id,
      timestamp: new Date(Date.parse("2026-11-22T15:54:00.000Z") + second * 1_000).toISOString(),
      event: { ...makeEvents(1)[0], id, role: "user", content_text: text },
    });
    const parent = prompt("antigravity-step-0-user", 0, "parent prompt");
    const workerA = prompt("src-3c3ed4f1:antigravity-step-0-user", 10, "worker A task");
    const workerB = prompt("src-a6d2b899:antigravity-step-0-user", 10, "worker B task");
    const later = prompt("antigravity-step-4-user", 20, "parent follow-up");
    holdRows([parent, workerA, workerB, later]);

    const { result } = renderHook(() => useSessionWorkspace(baseSession.id));

    expect(result.current.events.map((event) => event.content_text)).toEqual([
      "parent prompt",
      "worker A task",
      "worker B task",
      "parent follow-up",
    ]);
  });

  it("keeps polling visible, open sessions to refresh workspace runtime metadata", () => {
    renderHook(() => useSessionWorkspace(baseSession.id));

    expect(agentSessionMocks.useAgentSessionWorkspace).toHaveBeenCalled();
    expect(agentSessionMocks.useAgentSessionWorkspace.mock.calls[0]?.[0]).toBe(baseSession.id);
    expect(agentSessionMocks.useAgentSessionWorkspace.mock.calls[0]?.[1]).toMatchObject({
      refetchInterval: expect.any(Function),
    });
  });

  it.each([
    { closed: true, launchState: undefined },
    { closed: false, launchState: "failed" as const },
  ])("stops workspace and transcript polling for stale pending interactions when closed=$closed and launchState=$launchState", ({ closed, launchState }) => {
    let handlers: { onConnected?: () => void } | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });
    const activeSession = {
      ...baseSession,
      session_state: makeSessionStateFacts({
        mode: "console",
        pendingInteraction: true,
        activity: "quiescent",
        observedAt: "2026-07-20T12:00:00Z",
      }),
    };
    seedHookMocks(0, activeSession);
    const { rerender } = renderHook(() => useSessionWorkspace(baseSession.id));
    const interval = () => agentSessionMocks.useAgentSessionWorkspace.mock.calls.at(-1)?.[1]?.refetchInterval;
    expect(interval()({ state: { data: { session: activeSession } } })).toBe(5_000);

    const inactiveSession = {
      ...activeSession,
      session_state: makeSessionStateFacts({
        mode: "console",
        closed,
        launchState,
        pendingInteraction: true,
        activity: "quiescent",
        observedAt: "2026-07-20T12:00:00Z",
      }),
    };
    seedHookMocks(0, inactiveSession);
    rerender();

    expect(interval()({ state: { data: { session: inactiveSession } } })).toBe(false);

    expect(interval()({ state: { data: { session: inactiveSession }, error: new Error("offline") } })).toBe(false);

    // The connected-Console reconciliation path must not revive the poll.
    act(() => handlers?.onConnected?.());
    expect(interval()({ state: { data: { session: inactiveSession } } })).toBe(false);
  });

  it("opens the stream conservatively when the first workspace snapshot errors", () => {
    const error = new Error("workspace unavailable");
    agentSessionMocks.useAgentSessionWorkspace.mockReturnValue({
      data: undefined,
      isLoading: false,
      error,
    });

    renderHook(() => useSessionWorkspace(baseSession.id));

    const options = agentSessionMocks.useAgentSessionWorkspace.mock.calls[0]?.[1];
    expect(options?.refetchInterval({ state: { data: undefined, error } } as never)).toBe(5_000);
    expect(streamMocks.connectSessionWorkspaceStream).toHaveBeenCalledWith(
      baseSession.id,
      expect.any(Object),
      {
        previewKinds: ["thinking"],
        includeState: true,
        skipInitial: false,
        knownWorkspaceFingerprint: null,
      },
    );
  });

  it("opens the workspace stream with the rendered revision fingerprint", () => {
    renderHook(() => useSessionWorkspace(baseSession.id));

    expect(streamMocks.connectSessionWorkspaceStream).toHaveBeenCalledWith(
      baseSession.id,
      expect.any(Object),
      {
        previewKinds: ["thinking"],
        includeState: true,
        skipInitial: true,
        knownWorkspaceFingerprint: "sha256:workspace",
      },
    );
  });

  it("does not reconnect the workspace stream when a refetch advances the fingerprint", () => {
    const { rerender } = renderHook(() => useSessionWorkspace(baseSession.id));
    const firstResponse = agentSessionMocks.useAgentSessionWorkspace.mock.results.at(-1)?.value;

    agentSessionMocks.useAgentSessionWorkspace.mockReturnValue({
      ...firstResponse,
      data: {
        ...firstResponse.data,
        workspace_revision: {
          ...firstResponse.data.workspace_revision,
          fingerprint: "sha256:advanced",
        },
      },
    });

    rerender();

    expect(streamMocks.connectSessionWorkspaceStream).toHaveBeenCalledTimes(1);
  });

  it("keeps Console control state polling after the workspace stream connects", () => {
    let handlers: { onConnected?: () => void } | undefined;
    const consoleSession = {
      ...baseSession,
      session_state: makeSessionStateFacts({ mode: "console", startTurnAvailable: true }),
    };
    seedHookMocks(0, { session_state: consoleSession.session_state });
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });

    renderHook(() => useSessionWorkspace(baseSession.id));
    act(() => handlers?.onConnected?.());

    const options = agentSessionMocks.useAgentSessionWorkspace.mock.calls.at(-1)?.[1];
    expect(
      options?.refetchInterval({
        state: { data: { session: consoleSession }, error: null },
      } as never),
    ).toBe(5_000);
  });

  it("invalidates the workspace query itself when the SSE stream reports a change", () => {
    let handlers:
      | {
          onConnected?: (data?: { session_id: string; server_now_ms?: number }) => void;
          onWorkspaceChanged?: (data: {
            session_id: string;
            change_kind?: string | null;
            latest_event_id: number;
            thread_session_count: number;
            latest_event_emitted_at_ms?: number | null;
            server_fanout_at_ms?: number | null;
            server_now_ms?: number;
            pubsub_seq?: number;
          }) => void;
          onError?: () => void;
        }
      | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });

    renderHook(() => useSessionWorkspace(baseSession.id));

    act(() => {
      handlers?.onConnected?.();
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        latest_event_id: 99,
        thread_session_count: 1,
      });
    });

    expect(queryClientMocks.invalidateQueries).toHaveBeenCalledWith(
      { queryKey: ["agent-session-workspace", baseSession.id] },
      { cancelRefetch: false },
    );
  });


  it("routes a thinking preview to the transcript work window, not the composer dock or session head", () => {
    let handlers: { onWorkspaceChanged?: (data: Record<string, unknown>) => void } | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });
    const { result } = renderHook(() => useSessionWorkspace(baseSession.id));
    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        change_kind: "transcript_preview",
        latest_event_id: -5,
        thread_session_count: 1,
        transcript_preview: {
          event_id: 5,
          text: "weighing options",
          kind: "thinking",
          tool_name: null,
          event_origin: "live_provisional",
          timestamp: "2026-03-22T22:00:05Z",
          is_provisional: true,
          is_complete: false,
          is_stale: false,
        },
      });
    });
    expect(result.current.session?.transcript_preview ?? null).toBeNull();
    expect(result.current.streamThinkingAt).toBe("2026-03-22T22:00:05Z");
    const reasoning = result.current.items.filter((item) => item.kind === "reasoning");
    expect(reasoning).toHaveLength(1);
    expect(reasoning[0].kind === "reasoning" ? reasoning[0].event.content_text : null).toBe("weighing options");
  });

  it("does not start a new reply ahead of rows the host has announced", () => {
    seedHookMocks(2);
    let onWorkspaceChanged: ((data: Record<string, unknown>) => void) | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation(((
      _sessionId: string,
      handlers: { onWorkspaceChanged: (data: Record<string, unknown>) => void },
    ) => {
      onWorkspaceChanged = handlers.onWorkspaceChanged;
      return vi.fn();
    }) as never);
    const { result } = renderHook(() => useSessionWorkspace(baseSession.id));
    const reply = (text: string) => ({
      change_kind: "transcript_preview",
      transcript_preview: { kind: "reply", role: "assistant", text, event_id: 900, event_origin: "live_provisional", timestamp: new Date().toISOString() },
    });
    const drawn = () => result.current.events.map((event) => event.content_text);

    // Revision 11 is announced and the page holds 10: those rows come first.
    act(() => onWorkspaceChanged!({ change_kind: "ingest", transcript_preview: null, transcript_revision: 11 }));
    const rowsShown = syncMocks.follower.changed.mock.lastCall![0]!.shown!;
    act(() => onWorkspaceChanged!(reply("The fixtures")));
    act(() => onWorkspaceChanged!(reply("The fixtures are current")));
    expect(drawn()).not.toContain("The fixtures");

    act(() => rowsShown());
    expect(drawn()).toContain("The fixtures are current");
  });

  it("shows a waiting reply after two seconds when no read lands", () => {
    vi.useFakeTimers();
    try {
      seedHookMocks(2);
      let onWorkspaceChanged: ((data: Record<string, unknown>) => void) | undefined;
      streamMocks.connectSessionWorkspaceStream.mockImplementation(((
        _sessionId: string,
        handlers: { onWorkspaceChanged: (data: Record<string, unknown>) => void },
      ) => {
        onWorkspaceChanged = handlers.onWorkspaceChanged;
        return vi.fn();
      }) as never);
      const { result } = renderHook(() => useSessionWorkspace(baseSession.id));
      const reply = (text: string) => ({
        change_kind: "transcript_preview",
        transcript_preview: { kind: "reply", role: "assistant", text, event_id: 900, event_origin: "live_provisional", timestamp: new Date().toISOString() },
      });
      const drawn = () => result.current.events.map((event) => event.content_text);

      // Reads fail from here on, so the follower never says the rows are shown.
      act(() => onWorkspaceChanged!({ change_kind: "ingest", transcript_preview: null, transcript_revision: 11 }));
      act(() => onWorkspaceChanged!(reply("The fixtures")));
      act(() => { vi.advanceTimersByTime(1_000); });
      act(() => onWorkspaceChanged!(reply("The fixtures are current")));
      expect(drawn()).not.toContain("The fixtures are current");

      // Later frames do not restart the wait.
      act(() => { vi.advanceTimersByTime(1_000); });
      expect(drawn()).toContain("The fixtures are current");
      act(() => onWorkspaceChanged!(reply("The fixtures are current: each one")));
      expect(drawn()).toContain("The fixtures are current: each one");
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps the live thought through an ingest of the user's prompt", async () => {
    let handlers: { onWorkspaceChanged?: (data: Record<string, unknown>) => void } | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });
    const { result } = renderHook(() => useSessionWorkspace(baseSession.id));
    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        change_kind: "transcript_preview",
        latest_event_id: -5,
        thread_session_count: 1,
        transcript_preview: {
          event_id: 5,
          text: "weighing options",
          kind: "thinking",
          tool_name: null,
          event_origin: "live_provisional",
          timestamp: "2026-03-22T22:00:05Z",
          is_provisional: true,
          is_complete: false,
          is_stale: false,
        },
      });
    });
    expect(result.current.streamThinkingAt).toBe("2026-03-22T22:00:05Z");
    expect(result.current.items.some((item) => item.kind === "reasoning" && item.event.content_text === "weighing options")).toBe(true);
    // The durable prompt is ingested after thinking has started (Claude writes it late).
    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        change_kind: "ingest",
        latest_event_id: 77,
        thread_session_count: 1,
        transcript_preview: null,
      });
    });
    // ...and so does the retirement of the reply preview once the transcript round lands.
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    expect(result.current.streamThinkingAt).toBe("2026-03-22T22:00:05Z");
    expect(result.current.items.some((item) => item.kind === "reasoning" && item.event.content_text === "weighing options")).toBe(true);
  });

  it("keeps the live thought in the transcript when a tool starts", () => {
    // Cursor via OMP writes no durable row for minutes: the live thought and the
    // running call are all the page has, so a tool frame must not drop the thought.
    let handlers: { onWorkspaceChanged?: (data: Record<string, unknown>) => void } | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });
    const { result } = renderHook(() => useSessionWorkspace(baseSession.id));
    const frame = (preview: Record<string, unknown>) => ({
      session_id: baseSession.id,
      change_kind: "transcript_preview",
      latest_event_id: -5,
      thread_session_count: 1,
      transcript_preview: {
        event_origin: "live_provisional",
        is_provisional: true,
        is_complete: false,
        is_stale: false,
        ...preview,
      },
    });
    act(() => {
      handlers?.onWorkspaceChanged?.(
        frame({ event_id: 5, text: "weighing options", kind: "thinking", tool_name: null, timestamp: "2026-03-22T22:00:05Z" }),
      );
      handlers?.onWorkspaceChanged?.(
        frame({
          event_id: 6,
          text: "ls",
          kind: "tool",
          tool_name: "bash",
          tool_call_id: "call-1",
          tool_call_state: "running",
          tool_input_json: { command: "ls" },
          timestamp: "2026-03-22T22:00:06Z",
        }),
      );
    });
    expect(result.current.streamThinkingAt).toBe("2026-03-22T22:00:05Z");
    expect(result.current.items.some((item) => item.kind === "reasoning" && item.event.content_text === "weighing options")).toBe(true);
    expect(result.current.session?.transcript_preview?.tool_call_id).toBe("call-1");
  });

  it("keeps a running call through the ingest of a row that does not replace it", async () => {
    // OMP writes a hidden bookkeeping line as each tool starts; its ingest frame
    // says "no preview", and that must not retire the call it does not replace.
    let handlers: { onWorkspaceChanged?: (data: Record<string, unknown>) => void } | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });
    const { result } = renderHook(() => useSessionWorkspace(baseSession.id));
    const runningCallIds = () =>
      result.current.items.flatMap((item) => (item.kind === "tool" ? [item.interaction.callEvent?.tool_call_id] : []));
    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        change_kind: "transcript_preview",
        latest_event_id: -6,
        thread_session_count: 1,
        transcript_preview: {
          event_id: 6,
          text: "ls",
          kind: "tool",
          tool_name: "bash",
          tool_call_id: "call-1",
          tool_call_state: "running",
          tool_input_json: { command: "ls" },
          event_origin: "live_provisional",
          timestamp: "2026-03-22T22:00:06Z",
          is_provisional: true,
          is_complete: false,
          is_stale: false,
        },
      });
    });
    expect(runningCallIds()).toEqual(["call-1"]);
    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        change_kind: "ingest",
        latest_event_id: 78,
        thread_session_count: 1,
        transcript_preview: null,
      });
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    expect(runningCallIds()).toEqual(["call-1"]);
  });

  it("keeps runtime wakes off transcript query families", () => {
    let handlers:
      | {
          onWorkspaceChanged?: (data: {
            session_id: string;
            change_kind?: string | null;
            latest_event_id: number;
            thread_session_count: number;
          }) => void;
        }
      | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });

    renderHook(() => useSessionWorkspace(baseSession.id));

    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        change_kind: "runtime",
        latest_event_id: 0,
        thread_session_count: 1,
      });
    });

    // One header read per wake: not the transcript, and not the rail's
    // session list (an 800 ms catalog scan per update).
    expect(queryClientMocks.invalidateQueries).toHaveBeenCalledTimes(1);
    expect(queryClientMocks.invalidateQueries).toHaveBeenCalledWith(
      { queryKey: ["agent-session-workspace", baseSession.id] },
      { cancelRefetch: false },
    );
    expect(queryClientMocks.invalidateQueries).not.toHaveBeenCalledWith(
      { queryKey: ["agent-sessions"] },
      { cancelRefetch: false },
    );
  });

  it("reads the subagent list when a spawned worker commits", () => {
    let handlers:
      | {
          onWorkspaceChanged?: (data: {
            session_id: string;
            change_kind?: string | null;
            latest_event_id: number;
            thread_session_count: number;
          }) => void;
        }
      | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });

    renderHook(() => useSessionWorkspace(baseSession.id));
    queryClientMocks.invalidateQueries.mockClear();

    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        change_kind: "ingest_dependency",
        latest_event_id: 0,
        thread_session_count: 1,
      });
    });

    // The parent's transcript is silent while it waits on its workers, so the
    // worker's own commit is the only signal that the accordion is stale.
    expect(queryClientMocks.invalidateQueries).toHaveBeenCalledWith(
      { queryKey: ["session-subagents", baseSession.id] },
      { cancelRefetch: false },
    );
  });


  describe("asking for the transcript", () => {
    type Handlers = {
      onConnected: (data?: Record<string, unknown>) => void;
      onReplayGap: () => void;
      onWorkspaceChanged: (data: Record<string, unknown>) => void;
    };
    const open = () => {
      let handlers!: Handlers;
      streamMocks.connectSessionWorkspaceStream.mockImplementation(((_id: string, next: Handlers) => {
        handlers = next;
        return vi.fn();
      }) as never);
      const view = renderHook(() => useSessionWorkspace(baseSession.id));
      syncMocks.follower.changed.mockClear();
      return { ...view, handlers };
    };
    const frame = (change_kind: string | undefined, over = {}) =>
      ({ session_id: baseSession.id, change_kind, latest_event_id: 0, thread_session_count: 1, ...over });

    it("asks at once when it shows rows held from before", () => {
      renderHook(() => useSessionWorkspace(baseSession.id));
      expect(syncMocks.follower.changed).toHaveBeenCalledTimes(1);
    });

    it("asks with nothing held too, so a failed opening read is asked again", () => {
      syncMocks.heldTranscript.mockReturnValue(undefined);
      renderHook(() => useSessionWorkspace(baseSession.id));
      expect(syncMocks.follower.changed).toHaveBeenCalledTimes(1);
    });

    it.each(["ingest", "runtime", "console_turn", "interaction", "session", undefined])(
      "asks on a %s frame, whatever it says about the transcript", (kind) => {
        const { handlers } = open();
        act(() => handlers.onWorkspaceChanged(frame(kind)));
        expect(syncMocks.follower.changed).toHaveBeenCalledTimes(1);
      });

    it("asks on every attach and after lost frames", () => {
      const { handlers } = open();
      act(() => handlers.onConnected({ session_id: baseSession.id }));
      act(() => handlers.onReplayGap());
      expect(syncMocks.follower.changed).toHaveBeenCalledTimes(2);
    });

    it("does not ask for a live preview, which nothing has saved", () => {
      const { handlers } = open();
      act(() => handlers.onWorkspaceChanged(frame("transcript_preview", {
        transcript_preview: { event_id: 1, text: "hi", event_origin: "live_provisional", timestamp: "2026-03-14T12:01:21.000Z", is_provisional: true, is_stale: false },
      })));
      expect(syncMocks.follower.changed).not.toHaveBeenCalled();
    });

    // The server folds live text into the frame of whatever changed with it.
    it.each([
      ["a reply", "ingest", {}, {}],
      ["thinking", "ingest", { kind: "thinking" }, {}],
      ["a reply after a missed change", "transcript_preview", {}, { transcript_revision: 1_000_000 }],
    ])("asks when the frame of a saved change also carries %s", (_name, kind, preview, over) => {
      const { handlers } = open();
      act(() => handlers.onWorkspaceChanged(frame(kind, {
        transcript_preview: { event_id: 1, text: "hi", event_origin: "live_provisional", timestamp: "2026-03-14T12:01:21.000Z", is_provisional: true, is_stale: false, ...preview },
        ...over,
      })));
      expect(syncMocks.follower.changed).toHaveBeenCalledTimes(1);
    });

    it("asks when the polled header is ahead of the rows, as while the stream is down", () => {
      const { rerender } = open();
      const read = agentSessionMocks.useAgentSessionWorkspace.mock.results.at(-1)?.value;
      agentSessionMocks.useAgentSessionWorkspace.mockReturnValue({ ...read, data: { ...read.data, transcript_revision: 11 } });
      rerender();
      expect(syncMocks.follower.changed.mock.calls).toEqual([[{ revision: 11 }]]);
    });

    it("counts rows as read only when they are the server's and as new as the header", () => {
      const { result, rerender } = open();
      expect(result.current.transcriptCurrent).toBe(true);
      holdRows([], { saved: true });
      rerender();
      expect(result.current.transcriptCurrent).toBe(false);
    });

    it("loads back to a linked row once", async () => {
      syncMocks.syncTranscript.mockClear();
      const { rerender } = renderHook(() => useSessionWorkspace(baseSession.id, { highlightEventId: "far-away" }));
      await act(async () => undefined);
      rerender();
      expect(syncMocks.syncTranscript.mock.calls.map((call) => call.slice(1))).toEqual([[baseSession.id, "head", { reach: "far-away" }]]);
    });

    it("asks for a linked row again after a failure", async () => {
      vi.useFakeTimers();
      try {
        syncMocks.syncTranscript.mockReset().mockRejectedValueOnce(new Error("offline")).mockResolvedValue({ rows: [] });
        renderHook(() => useSessionWorkspace(baseSession.id, { highlightEventId: "far-away" }));
        await act(() => vi.advanceTimersByTimeAsync(20_000));
        expect(syncMocks.syncTranscript).toHaveBeenCalledTimes(2);
      } finally {
        vi.useRealTimers();
      }
    });

    it("opens farther back when the reader scrolls up, one request at a time", async () => {
      holdRows(makeEvents(3).map((event) => ({ kind: "event", session_id: baseSession.id, timestamp: event.timestamp, event })), { hasOlder: true });
      const { result } = renderHook(() => useSessionWorkspace(baseSession.id));
      syncMocks.syncTranscript.mockClear();
      expect(result.current.hasPreviousPage).toBe(true);
      await act(async () => {
        void result.current.fetchPreviousPage();
        void result.current.fetchPreviousPage();
      });
      expect(syncMocks.syncTranscript.mock.calls.map((call) => call.slice(1))).toEqual([[baseSession.id, "head", { extend: 200 }]]);
      expect(result.current.isFetchingPreviousPage).toBe(false);
    });
  });

  it("does not lose a runtime-only wake while a workspace refresh is active", async () => {
    let handlers:
      | {
          onWorkspaceChanged?: (data: {
            session_id: string;
            change_kind?: string | null;
            latest_event_id: number;
            thread_session_count: number;
          }) => void;
        }
      | undefined;
    let finishRefresh: (() => void) | undefined;
    const pendingRefresh = new Promise<void>((resolve) => {
      finishRefresh = resolve;
    });
    queryClientMocks.invalidateQueries.mockReturnValue(pendingRefresh);
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });

    renderHook(() => useSessionWorkspace(baseSession.id));

    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        change_kind: "runtime",
        latest_event_id: 1,
        thread_session_count: 1,
      });
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        change_kind: "runtime",
        latest_event_id: 2,
        thread_session_count: 1,
      });
    });

    expect(queryClientMocks.invalidateQueries).toHaveBeenCalledTimes(1);

    await act(async () => {
      finishRefresh?.();
      await pendingRefresh;
    });

    // The queued wake runs once the one-per-second interval has passed.
    expect(queryClientMocks.invalidateQueries).toHaveBeenCalledTimes(1);
    await waitFor(
      () => {
        expect(queryClientMocks.invalidateQueries).toHaveBeenCalledTimes(2);
      },
      { timeout: 2_500 },
    );
  });

  it("refreshes the header at most once a second however often the stream wakes", async () => {
    vi.useFakeTimers();
    try {
      let handlers:
        | {
            onWorkspaceChanged?: (data: {
              session_id: string;
              change_kind?: string | null;
              latest_event_id: number;
              thread_session_count: number;
            }) => void;
          }
        | undefined;
      queryClientMocks.invalidateQueries.mockResolvedValue(undefined);
      streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
        handlers = nextHandlers;
        return vi.fn();
      });

      renderHook(() => useSessionWorkspace(baseSession.id));
      const wake = (id: number) =>
        handlers?.onWorkspaceChanged?.({
          session_id: baseSession.id,
          change_kind: "runtime",
          latest_event_id: id,
          thread_session_count: 1,
        });

      // Four wakes a second for three seconds, as during an active turn.
      for (let tick = 0; tick < 12; tick += 1) {
        await act(async () => {
          wake(tick + 1);
          await vi.advanceTimersByTimeAsync(250);
        });
      }
      await act(async () => {
        await vi.advanceTimersByTimeAsync(1_000);
      });

      const headerReads = queryClientMocks.invalidateQueries.mock.calls.filter(
        ([filters]) => JSON.stringify(filters) === JSON.stringify({ queryKey: ["agent-session-workspace", baseSession.id] }),
      ).length;
      // The first wake reads at once, the last is not lost, nothing in between
      // runs faster than once a second.
      expect(headerReads).toBeGreaterThanOrEqual(3);
      expect(headerReads).toBeLessThanOrEqual(5);
    } finally {
      vi.useRealTimers();
    }
  });


  it("applies SSE transcript previews to the workspace cache before refetch", () => {
    let handlers:
      | {
          onConnected?: (data?: { session_id: string; server_now_ms?: number }) => void;
          onWorkspaceChanged?: (data: {
            session_id: string;
            latest_event_id: number;
            thread_session_count: number;
            latest_event_emitted_at_ms?: number | null;
            server_fanout_at_ms?: number | null;
            server_now_ms?: number;
            pubsub_seq?: number;
            transcript_preview?: {
              event_id: number;
              text: string;
              event_origin: string;
              timestamp: string;
              is_provisional: boolean;
              is_complete: boolean;
              content_cursor?: string | null;
              is_stale: boolean;
              stale_reason?: null;
            } | null;
          }) => void;
          onError?: () => void;
        }
      | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });

    renderHook(() => useSessionWorkspace(baseSession.id));

    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        latest_event_id: 80,
        thread_session_count: 1,
        transcript_preview: {
          event_id: 321,
          text: "Immediate live preview",
          event_origin: "live_provisional",
          timestamp: "2026-03-14T12:01:21.000Z",
          is_provisional: true,
          is_complete: false,
          content_cursor: "cursor-321",
          is_stale: false,
          stale_reason: null,
        },
      });
    });

    expect(queryClientMocks.setQueriesData).toHaveBeenCalledWith(
      { queryKey: ["agent-session-workspace", baseSession.id] },
      expect.any(Function),
    );

    const updater = queryClientMocks.setQueriesData.mock.calls[0]?.[1];
    const current = agentSessionMocks.useAgentSessionWorkspace.mock.results[0]?.value.data;
    const updated = updater(current);
    expect(updated.session.transcript_preview).toMatchObject({
      text: "Immediate live preview",
      event_id: 321,
    });
    expect(updated.thread.sessions[0].transcript_preview).toMatchObject({
      text: "Immediate live preview",
    });
  });

  it("lets streamed transcript previews render before query refetch work starts", () => {
    let handlers:
      | {
          onWorkspaceChanged?: (data: {
            session_id: string;
            latest_event_id: number;
            thread_session_count: number;
            transcript_preview?: {
              event_id: number;
              text: string;
              event_origin: string;
              timestamp: string;
              is_provisional: boolean;
              is_complete: boolean;
              content_cursor?: string | null;
              is_stale: boolean;
              stale_reason?: null;
            } | null;
          }) => void;
        }
      | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });

    renderHook(() => useSessionWorkspace(baseSession.id));

    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        latest_event_id: 80,
        thread_session_count: 1,
        transcript_preview: {
          event_id: 321,
          text: "Paint before refetch",
          event_origin: "live_provisional",
          timestamp: "2026-03-14T12:01:21.000Z",
          is_provisional: true,
          is_complete: false,
          content_cursor: "cursor-321",
          is_stale: false,
          stale_reason: null,
        },
      });
    });

    expect(queryClientMocks.setQueriesData).toHaveBeenCalled();
    expect(queryClientMocks.invalidateQueries).not.toHaveBeenCalled();
  });

  it("does not defer refetch for backend-stale streamed transcript previews", () => {
    let handlers:
      | {
          onWorkspaceChanged?: (data: {
            session_id: string;
            latest_event_id: number;
            thread_session_count: number;
            transcript_preview?: {
              event_id: number;
              text: string;
              event_origin: string;
              timestamp: string;
              is_provisional: boolean;
              is_complete: boolean;
              content_cursor?: string | null;
              is_stale: boolean;
              stale_reason?: string | null;
            } | null;
          }) => void;
        }
      | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });

    renderHook(() => useSessionWorkspace(baseSession.id));

    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        latest_event_id: 80,
        thread_session_count: 1,
        transcript_preview: {
          event_id: 321,
          text: "Expired preview must not delay durable refetch",
          event_origin: "live_provisional",
          timestamp: "2026-03-14T11:50:00.000Z",
          is_provisional: true,
          is_complete: false,
          content_cursor: "cursor-321",
          is_stale: true,
          stale_reason: "freshness_window_expired",
        },
      });
    });

    expect(queryClientMocks.setQueriesData).toHaveBeenCalled();
    expect(queryClientMocks.invalidateQueries).toHaveBeenCalledWith(
      { queryKey: ["agent-session-workspace", baseSession.id] },
      { cancelRefetch: false },
    );
  });

  it("keeps SSE transcript previews visible when query data is still stale", async () => {
    seedHookMocks(1);
    let handlers:
      | {
          onWorkspaceChanged?: (data: {
            session_id: string;
            latest_event_id: number;
            thread_session_count: number;
            transcript_preview?: {
              event_id: number;
              text: string;
              event_origin: string;
              timestamp: string;
              is_provisional: boolean;
              is_complete: boolean;
              content_cursor?: string | null;
              is_stale: boolean;
              stale_reason?: null;
            } | null;
          }) => void;
        }
      | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });

    const { result } = renderHook(() => useSessionWorkspace(baseSession.id));

    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        latest_event_id: 80,
        thread_session_count: 1,
        transcript_preview: {
          event_id: 321,
          text: "Preview from SSE before refetch wins",
          event_origin: "live_provisional",
          timestamp: "2026-03-14T12:01:21.000Z",
          is_provisional: true,
          is_complete: false,
          content_cursor: "cursor-321",
          is_stale: false,
          stale_reason: null,
        },
      });
    });

    await waitFor(() => {
      expect(result.current.events.map((event) => event.content_text)).toContain(
        "Preview from SSE before refetch wins",
      );
    });
  });

  it("keeps the live reply until its saved row is drawn, whatever was committed or read", async () => {
    // A host can commit a row it does not serve (seen 2026-12-02): neither
    // the commit nor a completed read retires the reply, only the row itself.
    seedHookMocks(1);
    let handlers:
      | {
          onWorkspaceChanged?: (data: Record<string, unknown> & { session_id: string; latest_event_id: number }) => void;
        }
      | undefined;
    let finishRefresh: (() => void) | undefined;
    const pendingRefresh = new Promise<void>((resolve) => {
      finishRefresh = resolve;
    });
    queryClientMocks.invalidateQueries.mockReturnValue(pendingRefresh);
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });

    const { result } = renderHook(() => useSessionWorkspace(baseSession.id));
    const texts = () => result.current.events.map((event) => event.content_text);

    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        change_kind: "transcript_preview",
        latest_event_id: -3,
        transcript_preview: {
          event_id: 3,
          text: "STRANGER_STEERED",
          event_origin: "live_provisional",
          timestamp: "2026-03-14T12:01:21.000Z",
          is_provisional: true,
          is_complete: true,
          is_stale: false,
        },
      });
    });
    await waitFor(() => expect(texts()).toContain("STRANGER_STEERED"));

    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        change_kind: "ingest",
        latest_event_id: 0,
        transcript_preview: null,
      });
    });
    expect(texts()).toContain("STRANGER_STEERED");

    await act(async () => {
      finishRefresh?.();
      await pendingRefresh;
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 50));
    });
    expect(texts()).toContain("STRANGER_STEERED");
  });

  it("waits to emit render telemetry until the latest SSE event is in the rendered projection", async () => {
    let handlers:
      | {
          onConnected?: (data?: { session_id: string; server_now_ms?: number }) => void;
          onWorkspaceChanged?: (data: {
            session_id: string;
            latest_event_id: number;
            thread_session_count: number;
            latest_event_emitted_at_ms?: number | null;
            server_fanout_at_ms?: number | null;
            server_now_ms?: number;
            pubsub_seq?: number;
          }) => void;
          onError?: () => void;
        }
      | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });

    seedHookMocks(80);
    const { rerender } = renderHook(() => useSessionWorkspace(baseSession.id));

    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        latest_event_id: 81,
        thread_session_count: 1,
        latest_event_emitted_at_ms: 1_779_220_000_000,
        server_fanout_at_ms: 1_779_220_000_150,
        server_now_ms: 1_779_220_000_100,
        pubsub_seq: 7,
      });
    });

    expect(renderBeaconMocks.emitRenderBeacon).not.toHaveBeenCalled();

    seedHookMocks(81);
    rerender();

    await waitFor(() => {
      expect(renderBeaconMocks.emitRenderBeacon).toHaveBeenCalledWith({
        sessionId: baseSession.id,
        latestEventId: 81,
        latestEventEmittedAtMs: 1_779_220_000_000,
        managed: false,
        serverFanoutAtMs: 1_779_220_000_150,
        clientReceivedAtMs: expect.any(Number),
        pubsubSeq: 7,
      });
    });
  });

  it("emits state telemetry only after the canonical catalog commit is rendered", async () => {
    let handlers:
      | {
          onWorkspaceChanged?: (data: {
            session_id: string;
            latest_event_id: number;
            thread_session_count: number;
            server_fanout_at_ms?: number | null;
            catalog_commit_seq?: number | null;
            pubsub_seq?: number;
          }) => void;
        }
      | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });

    seedHookMocks(80);
    const { rerender } = renderHook(() => useSessionWorkspace(baseSession.id));

    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        latest_event_id: 80,
        thread_session_count: 1,
        server_fanout_at_ms: 1_779_220_000_150,
        catalog_commit_seq: 42,
        pubsub_seq: 8,
      });
    });

    expect(renderBeaconMocks.emitStateRenderBeacon).not.toHaveBeenCalled();

    seedHookMocks(80, {
      session_state: {
        ...makeSessionStateFacts({ activity: "thinking", observedAt: "2026-03-14T12:01:22.000Z" }),
        commit_seq: 42,
      },
    });
    rerender();

    await waitFor(() => {
      expect(renderBeaconMocks.emitStateRenderBeacon).toHaveBeenCalledWith({
        sessionId: baseSession.id,
        catalogCommitSeq: 42,
        statePhase: "thinking",
        stateObservedAtMs: Date.parse("2026-03-14T12:01:22.000Z"),
        managed: false,
        serverFanoutAtMs: 1_779_220_000_150,
        clientReceivedAtMs: expect.any(Number),
        pubsubSeq: 8,
      });
    });
  });

  it("does not time the render of a wake replayed on reconnect", async () => {
    let handlers:
      | {
          onWorkspaceChanged?: (data: {
            session_id: string;
            latest_event_id: number;
            thread_session_count: number;
            server_fanout_at_ms?: number | null;
            catalog_commit_seq?: number | null;
            pubsub_seq?: number;
            replayed?: boolean;
          }) => void;
        }
      | undefined;
    streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
      handlers = nextHandlers;
      return vi.fn();
    });

    seedHookMocks(80);
    const { rerender } = renderHook(() => useSessionWorkspace(baseSession.id));

    act(() => {
      handlers?.onWorkspaceChanged?.({
        session_id: baseSession.id,
        latest_event_id: 80,
        thread_session_count: 1,
        // Published five minutes before the tab came back.
        server_fanout_at_ms: Date.now() - 300_000,
        catalog_commit_seq: 43,
        pubsub_seq: 9,
        replayed: true,
      });
    });
    seedHookMocks(80, {
      session_state: {
        ...makeSessionStateFacts({ activity: "thinking", observedAt: "2026-03-14T12:01:22.000Z" }),
        commit_seq: 43,
      },
    });
    rerender();

    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(renderBeaconMocks.emitStateRenderBeacon).not.toHaveBeenCalled();
  });

  it("stops polling settled sessions when the document is hidden", () => {
    visibilityMocks.useDocumentVisible.mockReturnValue(false);
    agentSessionMocks.useAgentSessionWorkspace.mockReturnValue({
      data: {
        session: {
          ...baseSession,
          ended_at: "2026-03-14T12:10:00.000Z",
          terminal_state: "session_ended",
          status: "completed",
          session_state: makeSessionStateFacts({ closed: true }),
          runtime_display: { ...baseSession.runtime_display, lifecycle: "closed" },
        },
        thread: {
          sessions: [
            {
              ...baseSession,
              ended_at: "2026-03-14T12:10:00.000Z",
              terminal_state: "session_ended",
              status: "completed",
            },
          ],
          head_session_id: baseSession.id,
          root_session_id: baseSession.id,
        },
        projection: {
          root_session_id: baseSession.id,
          focus_session_id: baseSession.id,
          head_session_id: baseSession.id,
          path_session_ids: [baseSession.id],
          items: [],
          total: 0,
          abandoned_events: 0,
        },
      },
      isLoading: false,
      error: null,
    });

    renderHook(() => useSessionWorkspace(baseSession.id));

    const refetchInterval = agentSessionMocks.useAgentSessionWorkspace.mock.calls[0]?.[1]?.refetchInterval;
    expect(
      refetchInterval?.({
        state: {
          data: {
            session: {
              ...baseSession,
              ended_at: "2026-03-14T12:10:00.000Z",
              terminal_state: "session_ended",
              status: "completed",
            },
          },
        },
      }),
    ).toBe(false);
  });

  it("builds a stitched seam row for cloud child sessions", () => {
    const parentSession = {
      ...baseSession,
      id: "session-parent",
      thread_head_session_id: "session-child",
      continuation_kind: "local",
      continued_from_session_id: null,
      origin_label: "Local",
      started_at: "2026-03-19T16:40:00Z",
    };
    const childSession = {
      ...baseSession,
      id: "session-child",
      thread_head_session_id: "session-child",
      continuation_kind: "cloud",
      continued_from_session_id: "session-parent",
      origin_label: "Cloud",
      started_at: "2026-03-19T16:45:00Z",
    };

    agentSessionMocks.useAgentSessionWorkspace.mockReturnValue({
      data: {
        session: childSession,
        thread: {
          sessions: [parentSession, childSession],
          head_session_id: childSession.id,
          root_session_id: parentSession.id,
        },
        projection: {
          root_session_id: parentSession.id,
          focus_session_id: childSession.id,
          head_session_id: childSession.id,
          path_session_ids: [parentSession.id, childSession.id],
          items: [
            {
              kind: "event",
              session_id: parentSession.id,
              timestamp: "2026-03-19T16:40:00Z",
              event: makeEvents(1)[0],
            },
            {
              kind: "seam",
              session_id: childSession.id,
              timestamp: "2026-03-19T16:45:00Z",
              continued_from_session_id: parentSession.id,
              continuation_kind: "cloud",
              origin_label: "Cloud",
              parent_origin_label: "Local",
              parent_continuation_kind: "local",
              branched_from_event_id: 12,
            },
          ],
          total: 2,
          abandoned_events: 0,
        },
      },
      isLoading: false,
      error: null,
    });
    holdRows([
              {
                kind: "event",
                session_id: parentSession.id,
                timestamp: "2026-03-19T16:40:00Z",
                event: makeEvents(1)[0],
              },
              {
                kind: "seam",
                session_id: childSession.id,
                timestamp: "2026-03-19T16:45:00Z",
                continued_from_session_id: parentSession.id,
                continuation_kind: "cloud",
                origin_label: "Cloud",
                parent_origin_label: "Local",
                parent_continuation_kind: "local",
                branched_from_event_id: 12,
              },
    ]);

    const { result } = renderHook(() => useSessionWorkspace(childSession.id));

    expect(result.current.items[1]).toEqual({
      kind: "seam",
      seam: {
        key: "seam:session-child:2026-03-19T16:45:00Z",
        sessionId: "session-child",
        label: "Continuation begins",
        description: "Synced Local history above. New continuation messages below.",
        timestamp: "2026-03-19T16:45:00Z",
      },
    });
  });

  it("derives highlight selection from the projection model without mutating manual selection", () => {
    const { result, rerender } = renderHook(
      ({ highlightEventId }: { highlightEventId: number | null }) =>
        useSessionWorkspace(baseSession.id, { highlightEventId }),
      {
        initialProps: { highlightEventId: null },
      },
    );

    act(() => {
      result.current.selectKey("message:4");
    });

    expect(result.current.selectedKey).toBe("message:4");

    rerender({ highlightEventId: 2 });
    expect(result.current.selectedKey).toBe("message:2");

    rerender({ highlightEventId: null });
    expect(result.current.selectedKey).toBe("message:4");
  });

  // Search/filter state tests moved to TimelinePane component tests —
  // that state now lives inside TimelinePane, not the hook.
});
