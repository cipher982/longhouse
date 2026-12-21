import { act, renderHook, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { settleRunningTools, useSessionWorkspace } from "../useSessionWorkspace";
import { makeSessionStateFacts } from "@/shared/test/sessionState";

const agentSessionMocks = vi.hoisted(() => ({
  useAgentSessionWorkspace: vi.fn(),
  useAgentSessionProjectionInfinite: vi.fn(),
  refreshAgentSessionProjectionTail: vi.fn(() => Promise.resolve(true)),
  applyPushedProjectionDelta: vi.fn(() => true),
  applyPushedInputRows: vi.fn(() => true),
  applyWakeRows: vi.fn(
    (): { applied: true; fullReadDue: boolean } | { applied: false; reason: string } => ({ applied: true, fullReadDue: false }),
  ),
  pushedProjectionDeltaMayApply: vi.fn(() => true),
  // The revision of the held transcript tail; tests move it as reads land.
  heldTranscriptRevision: vi.fn((): number | null => 10),
  heldTailHasRunningTool: vi.fn(() => false),
  heldInputsMayMove: vi.fn(() => false),
  heldInputsBehind: vi.fn(() => false),
  inputsAboveTailMayMove: vi.fn(() => false),
  markInputsAboveTailStale: vi.fn(),
  inputsAboveTailUnread: vi.fn(() => false),
  heldInputsMatch: vi.fn((): boolean | null => true),
  watchOlderPagesRestored: vi.fn((_sessionId: string, _listener: () => void) => () => {}),
  watchScrollBack: vi.fn((_queryClient: unknown, _sessionId: string, _listener: (undone: boolean) => void) => () => {}),
}));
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
vi.mock("@/shared/hooks/useDocumentVisible", () => visibilityMocks);
vi.mock("@/shared/api/agents", () => streamMocks);
vi.mock("../renderBeacon", () => renderBeaconMocks);
vi.mock("@tanstack/react-query", () => ({
  useQueryClient: () => queryClientMocks,
  // The hook also fetches this session's worker transcripts. They are optional
  // context, so the mock reports none rather than modelling a second fetch.
  useQuery: () => ({ data: undefined, isLoading: false, error: null }),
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
      projection: {
        root_session_id: baseSession.id,
        focus_session_id: baseSession.id,
        head_session_id: baseSession.id,
        path_session_ids: [baseSession.id],
        items: events.map((event) => ({
          kind: "event",
          session_id: baseSession.id,
          timestamp: event.timestamp,
          event,
        })),
        total: events.length,
        abandoned_events: 0,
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
  agentSessionMocks.useAgentSessionProjectionInfinite.mockReturnValue({
    data: {
      pages: [
        {
          page_offset: 0,
          items: events.map((event) => ({
            kind: "event",
            session_id: baseSession.id,
            timestamp: event.timestamp,
            event,
          })),
          total: events.length,
          abandoned_events: 0,
        },
      ],
    },
    isLoading: false,
    error: null,
    fetchPreviousPage: vi.fn(),
    hasPreviousPage: false,
    isFetchingPreviousPage: false,
  });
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
    agentSessionMocks.useAgentSessionProjectionInfinite.mockReturnValue({
      data: {
        pages: [
          {
            page_offset: 0,
            items: actionItems,
            total: actionItems.length,
            abandoned_events: 0,
          },
        ],
      },
      isLoading: false,
      error: null,
      fetchPreviousPage: vi.fn(),
      hasPreviousPage: false,
      isFetchingPreviousPage: false,
    });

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
    agentSessionMocks.useAgentSessionProjectionInfinite.mockReturnValue({
      data: {
        pages: [
          { page_offset: 0, items: [parent, workerA], total: 4, abandoned_events: 0 },
          // The newer page repeats one held row (a read that overlapped): that one row shows once.
          { page_offset: 2, items: [workerA, workerB, later], total: 4, abandoned_events: 0 },
        ],
      },
      isLoading: false,
      error: null,
      fetchPreviousPage: vi.fn(),
      hasPreviousPage: false,
      isFetchingPreviousPage: false,
    });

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
      limit: 200,
      branch_mode: "head",
      refetchInterval: expect.any(Function),
    });
    expect(agentSessionMocks.useAgentSessionProjectionInfinite).toHaveBeenCalledWith(baseSession.id, {
      limit: 200,
      branch_mode: "head",
      enabled: true,
      initialPage: expect.objectContaining({
        focus_session_id: baseSession.id,
      }),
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
        projectionDelta: true,
        wakeRows: true,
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
        projectionDelta: true,
        wakeRows: true,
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
    expect(queryClientMocks.invalidateQueries).not.toHaveBeenCalledWith(
      { queryKey: ["agent-session-projection-infinite", baseSession.id] },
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
    expect(queryClientMocks.invalidateQueries).not.toHaveBeenCalledWith(
      { queryKey: ["agent-session-projection-infinite", baseSession.id] },
      { cancelRefetch: false },
    );
  });


  describe("transcript revision sync", () => {
    type Handlers = {
      onConnected?: (data: Record<string, unknown>) => void;
      onWorkspaceChanged?: (data: Record<string, unknown>) => void;
      onProjectionDelta?: (data: Record<string, unknown>) => void;
    };
    let held: number | null = 10;
    const capture = () => {
      let handlers: Handlers | undefined;
      streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
        handlers = nextHandlers as Handlers;
        return vi.fn();
      });
      renderHook(() => useSessionWorkspace(baseSession.id));
      agentSessionMocks.refreshAgentSessionProjectionTail.mockClear();
      return () => handlers;
    };
    const flush = () => act(async () => {});
    const wait = (ms: number) =>
      act(async () => {
        await new Promise((resolve) => setTimeout(resolve, ms));
      });
    beforeEach(() => {
      held = 10;
      queryClientMocks.invalidateQueries.mockReset();
      agentSessionMocks.heldTranscriptRevision.mockImplementation(() => held);
      // A read brings the held tail up to the newest revision the test reported.
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementation(() => Promise.resolve(true));
    });
    it("starts a known missing delta before the stream connects and coalesces its confirmation", async () => {
      const head = { id: baseSession.id, session_state: { transcript: { transcript_revision: 12 } } };
      queryClientMocks.getQueriesData.mockReturnValueOnce([[["agent-sessions"], { sessions: [{ head }] }]]);
      let finish!: (ok: boolean) => void;
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementationOnce(
        () => new Promise<boolean>((resolve) => { finish = resolve; }),
      );
      agentSessionMocks.refreshAgentSessionProjectionTail.mockClear();
      renderHook(() => useSessionWorkspace(baseSession.id));
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      const handlers = streamMocks.connectSessionWorkspaceStream.mock.lastCall?.[1] as Handlers;
      act(() => handlers.onConnected?.({ transcript_revision: 12 }));
      held = 12;
      finish(true);
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
    });

    const ingest = (revision: number, extra: Record<string, unknown> = {}) => ({
      session_id: baseSession.id,
      change_kind: "ingest",
      latest_event_id: 0,
      thread_session_count: 1,
      transcript_preview: null,
      transcript_revision: revision,
      ...extra,
    });
    const delta = (revision: number) => ({
      session_id: baseSession.id,
      delta: { items: [], anchor_cursor: "c-1", transcript_revision: revision },
    });

    it("reads the transcript on the reattach frame when the server is ahead (2026-11-15 freeze)", async () => {
      const handlers = capture();
      // Exactly what the live-catalog stream sends on a fresh attachment.
      act(() =>
        handlers()?.onWorkspaceChanged?.({
          session_id: baseSession.id,
          stream_epoch: "same",
          latest_event_id: 0,
          server_now_ms: Date.now(),
          pubsub_seq: 0,
          transcript_revision: 15,
        }),
      );
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
    });

    it("reads on connect when the server is ahead and not when it is level", async () => {
      const handlers = capture();
      act(() => handlers()?.onConnected?.({ session_id: baseSession.id, transcript_revision: 10 }));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
      act(() => handlers()?.onConnected?.({ session_id: baseSession.id, transcript_revision: 12 }));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
    });

    it("reads when nothing is held yet", async () => {
      held = null;
      const handlers = capture();
      act(() => handlers()?.onConnected?.({ session_id: baseSession.id, transcript_revision: 3 }));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
    });

    it("leaves the transcript alone on a wake that is not about it", async () => {
      const handlers = capture();
      act(() =>
        handlers()?.onWorkspaceChanged?.({
          session_id: baseSession.id,
          change_kind: "runtime",
          latest_event_id: 0,
          thread_session_count: 1,
        }),
      );
      act(() => handlers()?.onWorkspaceChanged?.(ingest(10)));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
    });

    it("reads to be safe on an ingest that could not report a revision", async () => {
      const handlers = capture();
      const { transcript_revision: _omitted, ...withoutRevision } = ingest(0);
      act(() => handlers()?.onWorkspaceChanged?.(withoutRevision));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
    });

    it("coalesces a burst of newer revisions into one queued round", async () => {
      const handlers = capture();
      let finish: (value: boolean) => void = () => {};
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementationOnce(
        () => new Promise<boolean>((resolve) => (finish = resolve)),
      );
      act(() => handlers()?.onWorkspaceChanged?.(ingest(11)));
      act(() => handlers()?.onWorkspaceChanged?.(ingest(12)));
      act(() => handlers()?.onWorkspaceChanged?.(ingest(13)));
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      held = 11;
      await act(async () => finish(true));
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
    });

    it("does not queue a round for a revision the running round already covers", async () => {
      const handlers = capture();
      let finish: (value: boolean) => void = () => {};
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementationOnce(
        () => new Promise<boolean>((resolve) => (finish = resolve)),
      );
      act(() => handlers()?.onWorkspaceChanged?.(ingest(12)));
      // The workspace snapshot read beside it reports the same revision.
      act(() => handlers()?.onConnected?.({ session_id: baseSession.id, transcript_revision: 12 }));
      held = 12;
      await act(async () => finish(true));
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
    });

    it("keeps retrying with backoff while behind, and stops once caught up", async () => {
      const handlers = capture();
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementation(() => Promise.resolve(false));
      act(() => handlers()?.onWorkspaceChanged?.(ingest(11)));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      // A turn's last reply may be the last report for a while: no new frame
      // arrives, yet the page must still catch up.
      await wait(1_100);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      await wait(1_000);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementation(() => {
        held = 11;
        return Promise.resolve(true);
      });
      await wait(1_100);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(3);
      await wait(4_200);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(3);
    }, 15_000);

    it("reads the whole tail next when a read lands and leaves the page behind", async () => {
      // Dogfood 2026-12-11: a delta read that could not move the held tail
      // (held rows the server no longer served) was repeated once a second for
      // up to a minute while pushed rows waited on it.
      const handlers = capture();
      act(() => handlers()?.onWorkspaceChanged?.(ingest(11)));
      await flush();
      await wait(1_100);
      const calls = agentSessionMocks.refreshAgentSessionProjectionTail.mock.calls as unknown as Array<[unknown, string, { whole?: boolean }?]>;
      expect(calls.map((call) => call[2]?.whole ?? false)).toEqual([false, true]);
      // A whole read that falls short too backs off instead of spinning.
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementation(() => {
        held = 11;
        return Promise.resolve(true);
      });
      await wait(1_000);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      await wait(1_100);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(3);
      await wait(2_200);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(3);
    }, 10_000);

    it.each([
      { during: "initial load", loading: true, revisions: [11] },
      { during: "stream refresh", loading: false, revisions: [11, 12, 13] },
    ])("refreshes a busy subagent list once more after changes during $during", async ({ loading, revisions }) => {
      vi.useFakeTimers();
      try {
        const handlers = capture();
        queryClientMocks.isFetching.mockImplementation(({ queryKey }) =>
          loading && queryKey[0] === "session-subagents" ? 1 : 0,
        );
        let finish!: () => void;
        const pending = new Promise<void>((resolve) => { finish = resolve; });
        const readWorkers = vi.fn().mockReturnValueOnce(pending).mockResolvedValue(undefined);
        queryClientMocks.invalidateQueries.mockImplementation(({ queryKey }) =>
          queryKey[0] === "session-subagents" ? readWorkers() : Promise.resolve(),
        );
        agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementation(async () => {
          held = (held ?? 0) + 1;
          return true;
        });
        for (const revision of revisions) {
          act(() => handlers()?.onWorkspaceChanged?.(ingest(revision)));
          await flush();
        }
        expect(held).toBe(revisions.at(-1));
        expect(readWorkers).toHaveBeenCalledTimes(1);
        await act(async () => {
          queryClientMocks.isFetching.mockReturnValue(0);
          finish();
          await vi.advanceTimersByTimeAsync(2_000);
        });
        expect(readWorkers).toHaveBeenCalledTimes(2);
      } finally {
        queryClientMocks.isFetching.mockReset();
        vi.useRealTimers();
      }
    });

    it("recovers from a hung read on the next newer report", async () => {
      const handlers = capture();
      // The read's deadline fires: the round settles as a failure.
      let fail: (value: boolean) => void = () => {};
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementationOnce(
        () => new Promise<boolean>((resolve) => (fail = resolve)),
      );
      act(() => handlers()?.onWorkspaceChanged?.(ingest(11)));
      await act(async () => fail(false));
      act(() => handlers()?.onWorkspaceChanged?.(ingest(12)));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
    });

    it("applies pushed rows instead of reading the transcript over HTTP", async () => {
      const handlers = capture();
      agentSessionMocks.applyPushedProjectionDelta.mockImplementation(() => {
        held = 11;
        return true;
      });
      act(() => handlers()?.onWorkspaceChanged?.(ingest(11, { projection_delta: "follows" })));
      act(() => handlers()?.onProjectionDelta?.({ ...delta(11), inputs_moved: false }));
      await wait(2_200);
      expect(agentSessionMocks.applyPushedProjectionDelta).toHaveBeenCalledWith(
        expect.anything(),
        baseSession.id,
        delta(11).delta,
        { inputsMoved: false },
      );
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
    });

    it("tells a push whether the burst that sent it moved inputs", async () => {
      // A transcript-only push may pass a held input that may move: only a
      // receipt, turn or runtime write changes one. The delta frame says
      // which; the wake frame before it does not decide.
      const handlers = capture();
      const pushed = () => (agentSessionMocks.applyPushedProjectionDelta.mock.lastCall as unknown[] | undefined)?.[3];
      for (const [revision, frame, inputsMoved, expected] of [
        [11, { projection_delta: "follows", inputs_moved: true }, false, false],
        [12, { projection_delta: "follows" }, true, true],
        // A delta frame without the flag counts as moving inputs.
        [13, { projection_delta: "follows" }, undefined, true],
      ] as const) {
        agentSessionMocks.applyPushedProjectionDelta.mockImplementationOnce(() => {
          held = revision;
          return true;
        });
        act(() => handlers()?.onWorkspaceChanged?.(ingest(revision, frame)));
        act(() => handlers()?.onProjectionDelta?.({ ...delta(revision), inputs_moved: inputsMoved }));
        expect(pushed()).toEqual({ inputsMoved: expected });
      }
      // A push at the held revision takes the same flag.
      act(() => handlers()?.onProjectionDelta?.({ ...delta(13), inputs_moved: false }));
      expect((agentSessionMocks.applyPushedInputRows.mock.lastCall as unknown[] | undefined)?.[3]).toEqual({ inputsMoved: false });
    });

    it("reads over HTTP when the pushed rows cannot be applied", async () => {
      const handlers = capture();
      agentSessionMocks.applyPushedProjectionDelta.mockReturnValue(false);
      act(() => handlers()?.onWorkspaceChanged?.(ingest(11, { projection_delta: "follows" })));
      act(() => handlers()?.onProjectionDelta?.(delta(11)));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
    });

    it("takes a push at the held revision as input-row changes, reading the tail only when it cannot apply", async () => {
      // A receipt or turn change (a console_turn wake) moves an input row
      // without moving the transcript revision.
      const handlers = capture();
      agentSessionMocks.applyPushedProjectionDelta.mockClear();
      agentSessionMocks.applyPushedInputRows.mockClear();
      act(() => handlers()?.onProjectionDelta?.(delta(10)));
      await flush();
      expect(agentSessionMocks.applyPushedInputRows).toHaveBeenCalledWith(expect.anything(), baseSession.id, delta(10).delta, {
        inputsMoved: true,
      });
      expect(agentSessionMocks.applyPushedProjectionDelta).not.toHaveBeenCalled();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();

      agentSessionMocks.applyPushedInputRows.mockReturnValueOnce(false);
      act(() => handlers()?.onProjectionDelta?.(delta(10)));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
    });

    it("reads the tail when an input-moving wake at the held revision brings no pushed rows", async () => {
      // The server pushes the tail for a receipt, turn or runtime change; it
      // declines when an input that can still change sits above those rows.
      const handlers = capture();
      const wake = (change_kind: string, extra: Record<string, unknown> = {}) => ({
        ...ingest(10),
        change_kind,
        ...extra,
      });
      act(() => handlers()?.onWorkspaceChanged?.(wake("console_turn", { projection_delta: "follows" })));
      act(() => handlers()?.onWorkspaceChanged?.(wake("runtime")));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();

      act(() => handlers()?.onWorkspaceChanged?.(wake("console_turn")));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);

      agentSessionMocks.heldInputsMayMove.mockReturnValueOnce(true);
      act(() => handlers()?.onWorkspaceChanged?.(wake("runtime")));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);

      // The server checked: no input row changed, so there is nothing to read.
      agentSessionMocks.heldInputsMayMove.mockReturnValue(true);
      act(() => handlers()?.onWorkspaceChanged?.(wake("console_turn", { input_rows: "unchanged" })));
      act(() => handlers()?.onWorkspaceChanged?.(wake("runtime", { input_rows: "unchanged" })));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      agentSessionMocks.heldInputsMayMove.mockReturnValue(false);
    });

    it("reads the pages above the tail on a console_turn or runtime change while an input there may move, pushed rows or not", async () => {
      // A push carries the tail only: a change that settles an input held
      // above it (its turn ends, a wake's turn starts) reaches that page only
      // through the round's re-read.
      const handlers = capture();
      agentSessionMocks.inputsAboveTailMayMove.mockReturnValue(true);
      const wake = (change_kind: string, extra: Record<string, unknown> = {}) => ({
        ...ingest(10),
        change_kind,
        ...extra,
      });
      // Ingest frames change no input.
      act(() => handlers()?.onWorkspaceChanged?.(ingest(10, { projection_delta: "follows" })));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();

      act(() => handlers()?.onWorkspaceChanged?.(wake("console_turn", { projection_delta: "follows" })));
      act(() => handlers()?.onProjectionDelta?.(delta(10)));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      act(() => handlers()?.onWorkspaceChanged?.(wake("runtime", { projection_delta: "follows" })));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);

      // A frame whose newer revision starts a round reads once: that round re-reads too.
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementation(() => {
        held = 11;
        return Promise.resolve(true);
      });
      act(() => handlers()?.onWorkspaceChanged?.(wake("console_turn", { transcript_revision: 11 })));
      await flush();
      await wait(1_100);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(3);
      agentSessionMocks.inputsAboveTailMayMove.mockReturnValue(false);
    });

    it("reads the pages above the tail on a frame whose receipts changed, and nothing on an unchanged one", async () => {
      // "Unchanged" says no receipt changed since the last push: an input
      // above the tail read since is current, however long its turn runs.
      const handlers = capture();
      agentSessionMocks.inputsAboveTailMayMove.mockReturnValue(true);
      agentSessionMocks.inputsAboveTailUnread.mockReturnValue(true);
      try {
        for (let frame = 0; frame < 3; frame += 1) {
          act(() =>
            handlers()?.onWorkspaceChanged?.({ ...ingest(10), change_kind: "runtime", inputs_moved: true, input_rows: "unchanged" }),
          );
          await flush();
        }
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
        expect(agentSessionMocks.markInputsAboveTailStale).not.toHaveBeenCalled();
        for (const change_kind of ["console_turn", "runtime"]) {
          act(() => handlers()?.onWorkspaceChanged?.({ ...ingest(10), change_kind, inputs_moved: true }));
          await flush();
        }
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
        expect(agentSessionMocks.markInputsAboveTailStale).toHaveBeenCalledTimes(2);
      } finally {
        agentSessionMocks.inputsAboveTailMayMove.mockReturnValue(false);
        agentSessionMocks.inputsAboveTailUnread.mockReturnValue(false);
      }
    });

    it("reads after a page read by scrolling back lands: the whole tail when it undid a write", async () => {
      let landed: ((undone: boolean) => void) | undefined;
      agentSessionMocks.watchScrollBack.mockImplementation(
        (_queryClient: unknown, _sessionId: string, listener: (undone: boolean) => void) => {
          landed = listener;
          return () => {
            landed = undefined;
          };
        },
      );
      try {
        capture();
        await flush();
        expect(agentSessionMocks.watchScrollBack).toHaveBeenCalledWith(expect.anything(), baseSession.id, expect.any(Function));
        act(() => landed?.(false));
        await flush();
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenLastCalledWith(expect.anything(), baseSession.id, { whole: false });
        expect(agentSessionMocks.markInputsAboveTailStale).toHaveBeenCalledTimes(1);
        act(() => landed?.(true));
        await flush();
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenLastCalledWith(expect.anything(), baseSession.id, { whole: true });
      } finally {
        agentSessionMocks.watchScrollBack.mockImplementation(() => () => {});
      }
    });

    it("reads the older pages put back from the device's cache when an input on them may move", async () => {
      // The stream attached before the restore, so its attach saw nothing above the tail.
      let restored: (() => void) | undefined;
      agentSessionMocks.watchOlderPagesRestored.mockImplementation((_sessionId: string, listener: () => void) => {
        restored = listener;
        return () => {
          restored = undefined;
        };
      });
      try {
        const handlers = capture();
        act(() => handlers()?.onConnected?.({ transcript_revision: 10, inputs_sig: "aaaa" }));
        await flush();
        expect(agentSessionMocks.watchOlderPagesRestored).toHaveBeenCalledWith(baseSession.id, expect.any(Function));
        // Restored pages with nothing that may move: nothing to read.
        act(() => restored?.());
        await flush();
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
        agentSessionMocks.inputsAboveTailUnread.mockReturnValueOnce(true);
        act(() => restored?.());
        await flush();
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      } finally {
        agentSessionMocks.watchOlderPagesRestored.mockImplementation(() => () => {});
      }
    });

    it("reads the pages above the tail on an ingest frame whose burst also moved inputs, never on an ingest alone", async () => {
      // A turn that ends beside an ingest names the frame "ingest"; the
      // server flags the burst, and pushes the tail only.
      const handlers = capture();
      agentSessionMocks.inputsAboveTailMayMove.mockReturnValue(true);
      for (const [revision, flagged] of [[11, false], [12, true]] as const) {
        agentSessionMocks.applyPushedProjectionDelta.mockImplementationOnce(() => {
          held = revision;
          return true;
        });
        act(() =>
          handlers()?.onWorkspaceChanged?.(
            ingest(revision, { projection_delta: "follows", ...(flagged ? { inputs_moved: true } : {}) }),
          ),
        );
        act(() => handlers()?.onProjectionDelta?.(delta(revision)));
        await flush();
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(flagged ? 1 : 0);
      }
      // Rows on the wake, flagged the same way.
      agentSessionMocks.applyWakeRows.mockImplementationOnce(() => {
        held = 13;
        return { applied: true, fullReadDue: false };
      });
      act(() =>
        handlers()?.onWorkspaceChanged?.(
          ingest(13, { rows: { base_revision: 12, transcript_revision: 13, items: [], tool_states: {} }, inputs_moved: true }),
        ),
      );
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      await wait(2_200);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      agentSessionMocks.inputsAboveTailMayMove.mockReturnValue(false);
    });

    it("still reads input rows a declined push or a bare frame asked for after the read fails, through unchanged frames", async () => {
      // The server records what it pushed, so "unchanged" means unchanged
      // since a push this page declined: the failed read must not end there.
      const wake = (change_kind: string, extra: Record<string, unknown> = {}) => ({
        ...ingest(10),
        change_kind,
        ...extra,
      });
      for (const ask of ["declined push", "bare frame"] as const) {
        const handlers = capture();
        agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementation(() => Promise.resolve(false));
        if (ask === "declined push") {
          agentSessionMocks.applyPushedInputRows.mockReturnValueOnce(false);
          act(() => handlers()?.onProjectionDelta?.(delta(10)));
        } else {
          // The push ran out its time: no marker at all.
          act(() => handlers()?.onWorkspaceChanged?.(wake("console_turn")));
        }
        await flush();
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
        // "Unchanged" neither ends the debt nor reads past the backoff.
        act(() => handlers()?.onWorkspaceChanged?.(wake("console_turn", { input_rows: "unchanged" })));
        await flush();
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
        // The backoff retries though the page is not behind, and this time
        // the round lands.
        agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementation(() => Promise.resolve(true));
        await wait(1_100);
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
        // The rows are settled: nothing retries.
        act(() => handlers()?.onWorkspaceChanged?.(wake("console_turn", { input_rows: "unchanged" })));
        await wait(2_100);
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      }
    }, 15_000);

    it("reads input rows again when a change arrives while the round that would settle them runs", async () => {
      const handlers = capture();
      let land: (ok: boolean) => void = () => {};
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementationOnce(
        () => new Promise<boolean>((resolve) => (land = resolve)),
      );
      const turn = { ...ingest(10), change_kind: "console_turn" };
      act(() => handlers()?.onWorkspaceChanged?.(turn));
      // A second send lands while the first read runs; that read may predate it.
      act(() => handlers()?.onWorkspaceChanged?.(turn));
      await act(async () => land(true));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      await wait(1_100);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
    });

    it("retries with backoff when a round leaves newer rows with older inputs than the page had", async () => {
      // The round itself read once more at once (refreshAgentSessionProjectionTail).
      const handlers = capture();
      agentSessionMocks.heldInputsBehind.mockReturnValue(true);
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementation(() => {
        held = 11;
        return Promise.resolve(true);
      });
      act(() => handlers()?.onWorkspaceChanged?.(ingest(11)));
      await flush();
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      await wait(500);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      // The retry's read catches up.
      agentSessionMocks.heldInputsBehind.mockReturnValue(false);
      await wait(700);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      await wait(4_200);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
    }, 15_000);

    it("retries a round whose tail landed while inputs above it went unread, whatever started it", async () => {
      // An ingest round: the tail lands, the read for an input above it does
      // not (or the round ran out of reads).
      const handlers = capture();
      let rounds = 0;
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementation(() => {
        held = 11;
        rounds += 1;
        return Promise.resolve(rounds > 1);
      });
      agentSessionMocks.inputsAboveTailUnread.mockImplementation(() => rounds < 2);
      act(() => handlers()?.onWorkspaceChanged?.(ingest(11)));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      await wait(1_100);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      // That round closed the pass: no more reads.
      await wait(2_200);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      agentSessionMocks.inputsAboveTailUnread.mockImplementation(() => false);
    }, 10_000);

    it("keeps reading while the tail owes its inputs after a round that did not land", async () => {
      // An ingest round: the tail lands, a re-read above it sees an input move
      // to the newest rows, and the one more tail read that then owes fails.
      // The moved input is held nowhere until a read brings it.
      const handlers = capture();
      let rounds = 0;
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementation(() => {
        held = 11;
        rounds += 1;
        return Promise.resolve(rounds > 1);
      });
      agentSessionMocks.heldInputsBehind.mockImplementation(() => rounds < 2);
      act(() => handlers()?.onWorkspaceChanged?.(ingest(11)));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      await wait(1_100);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      await wait(2_200);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      agentSessionMocks.heldInputsBehind.mockImplementation(() => false);
    }, 10_000);

    it("reads input rows once on an attach whose receipts differ from the held page's", async () => {
      // A reconnect, a remount or a page from the cache: a receipt or turn
      // change in the gap leaves the revision where it was, and so does a
      // pushed delta the gap cut off. The attach names its receipts.
      const handlers = capture();
      agentSessionMocks.heldInputsMatch.mockReturnValueOnce(false);
      act(() => handlers()?.onConnected?.({ transcript_revision: 10, inputs_sig: "bbbb" }));
      await flush();
      expect(agentSessionMocks.heldInputsMatch).toHaveBeenCalledWith(expect.anything(), baseSession.id, "bbbb");
      // The whole tail: an input the page never held may stand before a
      // delta's rows.
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenLastCalledWith(expect.anything(), baseSession.id, { whole: true });
      // Behind as well: the one round reads both, whole.
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementation(() => {
        held = 12;
        return Promise.resolve(true);
      });
      agentSessionMocks.heldInputsMatch.mockReturnValueOnce(false);
      act(() => handlers()?.onConnected?.({ transcript_revision: 12, inputs_sig: "cccc" }));
      await flush();
      await wait(1_100);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenLastCalledWith(expect.anything(), baseSession.id, { whole: true });
      // The next round is a delta again.
      agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementation(() => {
        held = 13;
        return Promise.resolve(true);
      });
      act(() => handlers()?.onWorkspaceChanged?.(ingest(13)));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenLastCalledWith(expect.anything(), baseSession.id, { whole: false });
    });

    it("reads on an attach whose receipts match while input work is unfinished in the cache, after a remount too", async () => {
      // An older page's read failed, or the tail owes its inputs a read: the
      // retry went with the page that unmounted; the cache still says so.
      let handlers: Handlers | undefined;
      streamMocks.connectSessionWorkspaceStream.mockImplementation((_sessionId, nextHandlers) => {
        handlers = nextHandlers as Handlers;
        return vi.fn();
      });
      const first = renderHook(() => useSessionWorkspace(baseSession.id));
      act(() => handlers?.onConnected?.({ transcript_revision: 10, inputs_sig: "aaaa" }));
      await flush();
      first.unmount();
      agentSessionMocks.refreshAgentSessionProjectionTail.mockClear();

      renderHook(() => useSessionWorkspace(baseSession.id));
      agentSessionMocks.refreshAgentSessionProjectionTail.mockClear();
      for (const unfinished of ["older page", "tail"] as const) {
        if (unfinished === "older page") agentSessionMocks.inputsAboveTailUnread.mockReturnValueOnce(true);
        else agentSessionMocks.heldInputsBehind.mockReturnValueOnce(true);
        act(() => handlers?.onConnected?.({ transcript_revision: 10, inputs_sig: "aaaa" }));
        await flush();
      }
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      // A round, not the whole tail: the fingerprint matched.
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenLastCalledWith(expect.anything(), baseSession.id, { whole: false });
      // Nothing unfinished and receipts that match: nothing to read.
      act(() => handlers?.onConnected?.({ transcript_revision: 10, inputs_sig: "aaaa" }));
      await wait(1_100);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
    });

    it("does not read on an attach whose receipts match the held page's", async () => {
      const handlers = capture();
      agentSessionMocks.heldInputsMatch.mockReturnValueOnce(true);
      act(() => handlers()?.onConnected?.({ transcript_revision: 10, inputs_sig: "aaaa" }));
      await wait(1_100);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
    });

    it("compares the first read with an attach that came before it, and reads once if the receipts changed between", async () => {
      // The stream attaches before the page holds anything; a send is
      // cancelled elsewhere; then the first read lands, from before the cancel.
      const cacheListeners: Array<() => void> = [];
      queryClientMocks.getQueryCache.mockReturnValue({
        subscribe: (listener: () => void) => {
          cacheListeners.push(listener);
          return () => {};
        },
      });
      try {
        for (const changed of [true, false]) {
          cacheListeners.length = 0;
          const handlers = capture();
          agentSessionMocks.heldInputsMatch.mockReturnValueOnce(null);
          act(() => handlers()?.onConnected?.({ transcript_revision: 10, inputs_sig: "bbbb" }));
          await flush();
          expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
          // Cache changes before the first read lands compare nothing yet.
          agentSessionMocks.heldInputsMatch.mockReturnValueOnce(null);
          act(() => cacheListeners.forEach((listener) => listener()));
          await flush();
          expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
          // The first read lands.
          agentSessionMocks.heldInputsMatch.mockReturnValueOnce(!changed);
          act(() => cacheListeners.forEach((listener) => listener()));
          await flush();
          expect(agentSessionMocks.heldInputsMatch).toHaveBeenLastCalledWith(expect.anything(), baseSession.id, "bbbb");
          expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(changed ? 1 : 0);
          if (changed) {
            expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenLastCalledWith(expect.anything(), baseSession.id, { whole: true });
          }
          // Compared once.
          act(() => cacheListeners.forEach((listener) => listener()));
          await wait(1_100);
          expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(changed ? 1 : 0);
        }
      } finally {
        queryClientMocks.getQueryCache.mockReturnValue({ subscribe: () => () => {} });
      }
    });

    it("reads when a pushed newer revision holds older inputs than the page had", async () => {
      const handlers = capture();
      agentSessionMocks.applyPushedProjectionDelta.mockImplementation(() => {
        held = 11;
        return true;
      });
      agentSessionMocks.heldInputsBehind.mockReturnValueOnce(true);
      act(() => handlers()?.onWorkspaceChanged?.(ingest(11, { projection_delta: "follows" })));
      act(() => handlers()?.onProjectionDelta?.(delta(11)));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
    });

    it("reads over HTTP when the pushed rows never come", async () => {
      const handlers = capture();
      act(() => handlers()?.onWorkspaceChanged?.(ingest(11, { projection_delta: "follows" })));
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
      await wait(2_100);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
    });

    it("reads over HTTP at once when the pushed rows could not apply anyway", async () => {
      const handlers = capture();
      agentSessionMocks.pushedProjectionDeltaMayApply.mockReturnValueOnce(false);
      act(() => handlers()?.onWorkspaceChanged?.(ingest(11, { projection_delta: "follows" })));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
    });

    it("keeps waiting when the pushed rows stop short of a later ingest", async () => {
      const handlers = capture();
      agentSessionMocks.applyPushedProjectionDelta.mockImplementation(() => {
        held = 11;
        return true;
      });
      act(() => handlers()?.onWorkspaceChanged?.(ingest(11, { projection_delta: "follows" })));
      act(() => handlers()?.onWorkspaceChanged?.(ingest(12, { projection_delta: "follows" })));
      // The push for revision 11 lands; revision 12's rows are not in it.
      act(() => handlers()?.onProjectionDelta?.(delta(11)));
      await wait(2_100);
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
    });

    describe("rows on the wake", () => {
      const rowsFor = (base: number, next: number) => ({ base_revision: base, transcript_revision: next, items: [], tool_states: {} });
      const withRows = (base: number, next: number) => ingest(next, { rows: rowsFor(base, next) });
      beforeEach(() => {
        // The held transcript moves only when rows continue it exactly.
        agentSessionMocks.applyWakeRows.mockImplementation((_client: unknown, _session: unknown, rows: unknown) => {
          const { base_revision: base, transcript_revision: next } = rows as { base_revision: number; transcript_revision: number };
          if (held !== null && held >= next) return { applied: true, fullReadDue: false };
          if (held === base) {
            held = next;
            return { applied: true, fullReadDue: false };
          }
          return { applied: false, reason: held !== null && held < base ? "behind" : "revision" };
        });
      });

      it("applies them with no read and no wait", async () => {
        const handlers = capture();
        act(() => handlers()?.onWorkspaceChanged?.(withRows(10, 11)));
        await wait(2_200);
        expect(held).toBe(11);
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
      });

      it("reads at once when they cannot continue what is held", async () => {
        const handlers = capture();
        held = 12;
        act(() => handlers()?.onWorkspaceChanged?.(withRows(11, 13)));
        await flush();
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      });

      it("applies two commits' rows that arrive out of order, in order", async () => {
        const handlers = capture();
        act(() => handlers()?.onWorkspaceChanged?.(withRows(11, 12)));
        expect(held).toBe(10);
        act(() => handlers()?.onWorkspaceChanged?.(withRows(10, 11)));
        expect(held).toBe(12);
        await wait(400);
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
      });

      it("reads when the wake they follow never comes", async () => {
        const handlers = capture();
        act(() => handlers()?.onWorkspaceChanged?.(withRows(11, 12)));
        await flush();
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
        await wait(400);
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      });

      it("continues from a read that was running when they arrived", async () => {
        const handlers = capture();
        let finish: (value: boolean) => void = () => {};
        agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementationOnce(
          () => new Promise<boolean>((resolve) => (finish = resolve)),
        );
        // A commit with no rows (a user's prompt) is read; the next commit's rows follow it.
        act(() => handlers()?.onWorkspaceChanged?.(ingest(11, { rows_skipped: "user_row" })));
        act(() => handlers()?.onWorkspaceChanged?.(withRows(11, 12)));
        held = 11;
        await act(async () => finish(true));
        await wait(400);
        expect(held).toBe(12);
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      });

      it("reads within the gap wait when rows that came during a read still wait after it", async () => {
        const handlers = capture();
        let finish: (value: boolean) => void = () => {};
        agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementationOnce(
          () => new Promise<boolean>((resolve) => (finish = resolve)),
        );
        act(() => handlers()?.onWorkspaceChanged?.(ingest(11, { rows_skipped: "user_row" })));
        // These follow 12, which neither the read nor any wake brings.
        act(() => handlers()?.onWorkspaceChanged?.(withRows(12, 13)));
        held = 11;
        await act(async () => finish(true));
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
        await wait(400);
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      });

      it("reads at once when waiting rows are refused once the revision they follow lands", async () => {
        // Review of de1f5b4ea, finding 1: the rows for 12 wait on 11; 11 lands
        // with a provisional tool start, so 12 can no longer continue the held
        // rows. Before: the waiting rows were dropped, the gap wait stopped,
        // and nothing read 12 until an unrelated wake.
        const handlers = capture();
        const refused = rowsFor(11, 12);
        agentSessionMocks.applyWakeRows.mockImplementation((_client: unknown, _session: unknown, rows: unknown) => {
          if (rows === refused) return { applied: false, reason: held === 11 ? "tool_start" : "behind" };
          held = 11;
          return { applied: true, fullReadDue: false };
        });
        act(() => handlers()?.onWorkspaceChanged?.(ingest(12, { rows: refused })));
        act(() => handlers()?.onWorkspaceChanged?.(withRows(10, 11)));
        await flush();
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      });

      it("reads at once when rows a read left waiting are refused at its end", async () => {
        const handlers = capture();
        const refused = rowsFor(11, 12);
        agentSessionMocks.applyWakeRows.mockImplementation((_client: unknown, _session: unknown, rows: unknown) => {
          if (rows === refused) return { applied: false, reason: held === 11 ? "turn_end" : "behind" };
          return { applied: false, reason: "revision" };
        });
        let finish: (value: boolean) => void = () => {};
        agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementationOnce(
          () => new Promise<boolean>((resolve) => (finish = resolve)),
        );
        act(() => handlers()?.onWorkspaceChanged?.(ingest(11, { rows_skipped: "user_row" })));
        act(() => handlers()?.onWorkspaceChanged?.(ingest(12, { rows: refused })));
        held = 11;
        await act(async () => finish(true));
        await flush();
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(2);
      });

      it("applies waiting rows as soon as a pushed delta brings the revision they follow", async () => {
        // Finding 5: a user's prompt is skipped and pushed as a delta; the
        // reply's rows follow it and wait. Before: they waited for the gap
        // timer even after the delta landed.
        const handlers = capture();
        agentSessionMocks.applyPushedProjectionDelta.mockImplementation(() => {
          held = 11;
          return true;
        });
        act(() => handlers()?.onWorkspaceChanged?.(ingest(11, { rows_skipped: "user_row", projection_delta: "follows" })));
        act(() => handlers()?.onWorkspaceChanged?.(withRows(11, 12)));
        act(() => handlers()?.onProjectionDelta?.(delta(11)));
        expect(held).toBe(12);
        await wait(2_200);
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
      });

      it("lets a pushed delta that is on its way land the waiting rows, not the gap read", async () => {
        const handlers = capture();
        agentSessionMocks.applyPushedProjectionDelta.mockImplementation(() => {
          held = 11;
          return true;
        });
        act(() => handlers()?.onWorkspaceChanged?.(ingest(11, { rows_skipped: "user_row", projection_delta: "follows" })));
        act(() => handlers()?.onWorkspaceChanged?.(withRows(11, 12)));
        // The delta takes longer than the gap wait, and less than its own.
        await wait(500);
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
        act(() => handlers()?.onProjectionDelta?.(delta(11)));
        expect(held).toBe(12);
        await wait(2_000);
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).not.toHaveBeenCalled();
      });

      it("reads once when the pushed delta the waiting rows need never comes", async () => {
        const handlers = capture();
        act(() => handlers()?.onWorkspaceChanged?.(ingest(11, { rows_skipped: "user_row", projection_delta: "follows" })));
        act(() => handlers()?.onWorkspaceChanged?.(withRows(11, 12)));
        agentSessionMocks.refreshAgentSessionProjectionTail.mockImplementation(() => {
          held = 12;
          return Promise.resolve(true);
        });
        await wait(2_200);
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
        expect(held).toBe(12);
      });

      it("runs the once-a-minute full read after the rows, not instead of them", async () => {
        const handlers = capture();
        agentSessionMocks.applyWakeRows.mockImplementationOnce(() => {
          held = 11;
          return { applied: true, fullReadDue: true };
        });
        act(() => handlers()?.onWorkspaceChanged?.(withRows(10, 11)));
        expect(held).toBe(11);
        await flush();
        expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalledTimes(1);
      });
    });

    it("reads when a polled workspace snapshot reports a newer revision", async () => {
      capture();
      const current = agentSessionMocks.useAgentSessionWorkspace.mock.results.at(-1)?.value;
      agentSessionMocks.useAgentSessionWorkspace.mockReturnValue({
        ...current,
        data: { ...current.data, projection: { ...current.data.projection, transcript_revision: 14 } },
      });
      renderHook(() => useSessionWorkspace(baseSession.id));
      await flush();
      expect(agentSessionMocks.refreshAgentSessionProjectionTail).toHaveBeenCalled();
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
    agentSessionMocks.useAgentSessionProjectionInfinite.mockReturnValue({
      data: {
        pages: [
          {
            page_offset: 0,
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
        ],
      },
      isLoading: false,
      error: null,
      fetchPreviousPage: vi.fn(),
      hasPreviousPage: false,
      isFetchingPreviousPage: false,
    });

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

  it("keeps older projection pages above the live tail window in display order", () => {
    const events = makeEvents(4);

    agentSessionMocks.useAgentSessionProjectionInfinite.mockReturnValue({
      data: {
        pages: [
          {
            page_offset: 2,
            items: events.slice(2).map((event) => ({
              kind: "event",
              session_id: baseSession.id,
              timestamp: event.timestamp,
              event,
            })),
            total: events.length,
            abandoned_events: 0,
          },
          {
            page_offset: 0,
            items: events.slice(0, 2).map((event) => ({
              kind: "event",
              session_id: baseSession.id,
              timestamp: event.timestamp,
              event,
            })),
            total: events.length,
            abandoned_events: 0,
          },
        ],
      },
      isLoading: false,
      error: null,
      fetchPreviousPage: vi.fn(),
      hasPreviousPage: false,
      isFetchingPreviousPage: false,
    });

    const { result } = renderHook(() => useSessionWorkspace(baseSession.id));

    expect(
      result.current.items
        .filter((item) => item.kind === "message")
        .map((item) => item.event.id),
    ).toEqual([1, 2, 3, 4]);
  });

  it("reads transcript counts from the live tail page, not an older page", () => {
    const events = makeEvents(4);
    const page = (slice: typeof events, total: number, abandoned: number) => ({
      generation_id: "gen-1",
      items: slice.map((event) => ({
        kind: "event",
        session_id: baseSession.id,
        timestamp: event.timestamp,
        event,
      })),
      total,
      abandoned_events: abandoned,
    });
    agentSessionMocks.useAgentSessionProjectionInfinite.mockReturnValue({
      // Scrolled up: the older page loaded when the session had 3 entries;
      // the tail has been refreshed since.
      data: { pages: [page(events.slice(0, 2), 3, 0), page(events.slice(2), 4, 1)] },
      isLoading: false,
      error: null,
      fetchPreviousPage: vi.fn(),
      hasPreviousPage: false,
      isFetchingPreviousPage: false,
    });

    const { result } = renderHook(() => useSessionWorkspace(baseSession.id));

    expect(result.current.totalEntries).toBe(4);
    expect(result.current.abandonedEvents).toBe(1);
  });

  it("shows the newest copy of a row held on two pages, where it first appears", () => {
    // An older page still holds the copy from when the row was running; the
    // tail read since holds it finished. First-wins showed the stale one.
    const events = makeEvents(3);
    const item = (event: (typeof events)[number]) => ({
      kind: "event",
      session_id: baseSession.id,
      timestamp: event.timestamp,
      event,
    });
    const stale = { ...events[1], content_text: "STALE copy" };
    const fresh = { ...events[1], content_text: "FRESH copy" };
    agentSessionMocks.useAgentSessionProjectionInfinite.mockReturnValue({
      data: {
        pages: [
          { generation_id: "gen-1", items: [item(events[0]), item(stale)], total: 3, abandoned_events: 0 },
          { generation_id: "gen-1", items: [item(fresh), item(events[2])], total: 3, abandoned_events: 0 },
        ],
      },
      isLoading: false,
      error: null,
      fetchPreviousPage: vi.fn(),
      hasPreviousPage: false,
      isFetchingPreviousPage: false,
    });

    const { result } = renderHook(() => useSessionWorkspace(baseSession.id));

    const messages = result.current.items.filter((entry) => entry.kind === "message");
    expect(messages.map((entry) => entry.event.id)).toEqual([1, 2, 3]);
    expect(messages[1].kind === "message" && messages[1].event.content_text).toBe("FRESH copy");
  });

  it("draws an input held on two pages once, where the tail page puts it", () => {
    // A wake waiting for its turn was anchored at its own time on an older
    // page; when its turn started the server moved it near the tail.
    const events = makeEvents(4);
    const item = (event: (typeof events)[number]) => ({
      kind: "event",
      session_id: baseSession.id,
      timestamp: event.timestamp,
      event,
    });
    const wake = (status: string) => ({
      kind: "input",
      session_id: baseSession.id,
      timestamp: events[0].timestamp,
      placement: "anchored",
      input: { client_request_id: "wake:1", origin: "wake", text: "Scheduled wake-up", intent: "auto", status },
    });
    agentSessionMocks.useAgentSessionProjectionInfinite.mockReturnValue({
      data: {
        pages: [
          { generation_id: "gen-1", items: [item(events[0]), wake("queued"), item(events[1])], total: 4, abandoned_events: 0 },
          { generation_id: "gen-1", items: [item(events[2]), wake("delivered"), item(events[3])], total: 4, abandoned_events: 0 },
        ],
      },
      isLoading: false,
      error: null,
      fetchPreviousPage: vi.fn(),
      hasPreviousPage: false,
      isFetchingPreviousPage: false,
    });

    const { result } = renderHook(() => useSessionWorkspace(baseSession.id));

    expect(result.current.inputRows).toEqual([
      expect.objectContaining({ placement: "anchored", after: 2, input: expect.objectContaining({ status: "delivered" }) }),
    ]);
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

describe("settleRunningTools", () => {
  const running = { kind: "event", session_id: "s", timestamp: "t", event: { id: 1, tool_call_state: "running" } };
  const done = { kind: "event", session_id: "s", timestamp: "t", event: { id: 2, tool_call_state: "completed" } };
  const items = [running, done] as never[];
  const session = (lifecycle: string, provider = "claude", run: string | null = null) =>
    ({ provider, runtime_display: { lifecycle }, session_state: { run: run ? { lifecycle: run } : null } }) as never;

  it("drops a running tool once the session closes, as the server reads it", () => {
    const settled = settleRunningTools(items, session("closed"));
    expect(settled.map((item: { event: { tool_call_state: string } }) => item.event.tool_call_state)).toEqual([
      "dropped",
      "completed",
    ]);
  });

  it("completes a running Cursor tool once its run ends", () => {
    const settled = settleRunningTools(items, session("open", "cursor", "ended"));
    expect((settled[0] as { event: { tool_call_state: string } }).event.tool_call_state).toBe("completed");
  });

  it("leaves an open session's rows untouched", () => {
    expect(settleRunningTools(items, session("open"))).toBe(items);
  });
});
