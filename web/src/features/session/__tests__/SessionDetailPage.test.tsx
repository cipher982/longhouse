import * as React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { openWork } from "./openWork";
import userEvent from "@testing-library/user-event";
import * as reactRouter from "react-router";
import { Route, Routes } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { toast } from "react-hot-toast";
import { buildTimelineModel } from "@/shared/session/model";
import type {
  AgentSession,
  AgentSessionProjectionItem,
  SessionCapabilities,
  SessionPauseRequest,
  SessionRuntimeDisplay,
} from "@/shared/api/agents";
import { makeSessionStateFacts } from "@/shared/test/sessionState";
import { TestRouter } from "@/shared/test/test-utils";
import type { SessionStateFacts } from "@/shared/api/agents";
import { BackgroundWorkLine } from "../BackgroundTaskRoster";
import SessionDetailPage from "../SessionDetailPage";
import type { Worker } from "@/shared/session/model/agentWave";
import { servedShellText } from "@/shared/test/servedCallText";
import { ConfirmProvider } from "@/shared/ui/confirm/ConfirmProvider";

const workspaceMocks = vi.hoisted(() => ({
  useSessionWorkspace: vi.fn(),
}));
const wallClockMocks = vi.hoisted(() => ({
  useWallClock: vi.fn(),
}));
const agentApiMocks = vi.hoisted(() => ({
  createSessionResumeIntent: vi.fn(),
  respondToPauseRequest: vi.fn(),
  setSessionDone: vi.fn(),
}));
const userDataMocks = vi.hoisted(() => ({
  deleteSession: vi.fn(),
}));
const authMocks = vi.hoisted(() => ({
  useAuth: vi.fn(),
}));
const clipboardMocks = vi.hoisted(() => ({
  copyToClipboard: vi.fn(),
}));

vi.mock("../useSessionWorkspace", () => ({
  useSessionWorkspace: workspaceMocks.useSessionWorkspace,
}));
vi.mock("@/shared/hooks/useWallClock", () => ({
  useWallClock: wallClockMocks.useWallClock,
}));

vi.mock("@/shared/lib/readiness-contract", () => ({
  useReadinessFlag: vi.fn(),
}));

vi.mock("@/features/auth/auth", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/features/auth/auth")>();
  return {
    ...actual,
    useAuth: authMocks.useAuth,
  };
});

vi.mock("@/shared/api/userData", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/shared/api/userData")>();
  return { ...actual, deleteSession: userDataMocks.deleteSession };
});

vi.mock("@/shared/lib/clipboard", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/shared/lib/clipboard")>();
  return {
    ...actual,
    copyToClipboard: clipboardMocks.copyToClipboard,
  };
});

vi.mock("react-hot-toast", () => {
  const toastFn = vi.fn();
  const toast = Object.assign(toastFn, {
    success: vi.fn(),
    error: vi.fn(),
    dismiss: vi.fn(),
  });
  return {
    toast,
    default: toast,
  };
});

vi.mock("@/shared/api/agents", async (importOriginal) => {
  const actual =
    await importOriginal<typeof import("@/shared/api/agents")>();
  return {
    ...actual,
    createSessionResumeIntent: agentApiMocks.createSessionResumeIntent,
    respondToPauseRequest: agentApiMocks.respondToPauseRequest,
    setSessionDone: agentApiMocks.setSessionDone,
    fetchSessionTurnIndex: vi.fn(async (sessionId: string) => ({
      session_id: sessionId,
      generation_id: null,
      branch_mode: "head",
      total_turns: 0,
      turns: [],
      objects_indexed: 0,
      objects_decoded: 0,
    })),
  };
});

vi.mock("../chat/SessionChat", () => ({
  SessionChat: ({
    session,
    composerDisabledReason,
    composerDisabledAction,
    managedLaunchSuggestion,
    composerHeaderAccessory,
  }: {
    session?: {
      session_state?: SessionStateFacts | null;
      pending_background_agent_count?: number | null;
    };
    composerDisabledReason?: string | null;
    composerDisabledAction?: React.ReactNode;
    managedLaunchSuggestion?: { command: string } | null;
    composerHeaderAccessory?: React.ReactNode;
  }) => (
    <div
      data-testid="session-chat"
      data-disabled-reason={composerDisabledReason ?? ""}
      data-launch-command={managedLaunchSuggestion?.command ?? ""}
    >
      session-chat
      <BackgroundWorkLine
        delegation={session?.session_state?.delegation}
        pendingBackgroundAgentCount={session?.pending_background_agent_count}
        nowMs={Date.parse("2026-03-22T22:04:20Z")}
      />
      {composerHeaderAccessory}
      {composerDisabledAction}
    </div>
  ),
}));

async function openInfoDrawer(user: ReturnType<typeof userEvent.setup>) {
  await user.click(screen.getByTestId("session-overflow-menu"));
  await user.click(screen.getByTestId("session-info-button"));
}

function makeCapabilities(
  overrides: Partial<SessionCapabilities> = {},
): SessionCapabilities {
  return {
    live_control_available: true,
    host_reattach_available: true,
    reply_to_live_session_available: true,
    ...overrides,
  };
}

function makeRuntimeDisplay(
  overrides: Partial<SessionRuntimeDisplay> = {},
): SessionRuntimeDisplay {
  return {
    truth_tier: "managed-local",
    signal_tier: "phase_signal",
    state: "running",
    tone: "running",
    headline: "Working",
    detail: "Using Shell",
    phase_label: "Using Shell",
    compact_tool_label: "Shell",
    is_live: true,
    is_executing: true,
    needs_attention: false,
    is_idle: false,
    is_stalled: false,
    is_managed_local_truth: true,
    has_signal: true,
    control_path: "managed",
    activity_recency: "live",
    lifecycle: "open",
    host_state: "online",
    terminal_reason: null,
    pause_request: null,
    ...overrides,
  };
}

function makePauseRequest(
  overrides: Partial<SessionPauseRequest> = {},
): SessionPauseRequest {
  return {
    id: "pause-1",
    session_id: "session-codex",
    runtime_key: "codex:session-codex",
    kind: "structured_question",
    status: "pending",
    provider: "codex",
    can_respond: true,
    title: "Choose storage",
    summary: "The agent needs a product decision.",
    tool_name: "requestUserInput",
    questions: [
      {
        id: "storage",
        header: "Storage",
        question: "Which storage backend should I use?",
        multi_select: false,
        options: [
          { label: "SQLite", description: "Keep it local." },
          { label: "Postgres", description: "Use a service." },
        ],
      },
    ],
    occurred_at: "2026-03-22T22:04:00Z",
    last_seen_at: "2026-03-22T22:04:00Z",
    resolved_at: null,
    expires_at: null,
    ...overrides,
  };
}

function makeSession(overrides: Partial<AgentSession> = {}): AgentSession {
  const capabilities = overrides.capabilities ?? makeCapabilities();
  const runtimeDisplay = overrides.runtime_display ?? makeRuntimeDisplay();
  const access =
    runtimeDisplay.control_path === "managed"
      ? capabilities.live_control_available
        ? "live_control"
        : capabilities.host_reattach_available
          ? "reattach"
          : null
      : "search_only";
  const activity =
    runtimeDisplay.state === "running"
      ? "executing"
      : runtimeDisplay.state === "thinking"
        ? "thinking"
        : runtimeDisplay.state === "idle" ||
            runtimeDisplay.state === "needs_user"
          ? "quiescent"
          : runtimeDisplay.state === "blocked" ||
              runtimeDisplay.state === "stalled"
            ? runtimeDisplay.state
            : "unknown";
  return {
    id: "session-codex",
    provider: "codex",
    project: "zerg",
    device_id: "cinder",
    environment: "development",
    cwd: "/Users/example/git/zerg",
    git_repo: "git@github.com:cipher982/longhouse.git",
    git_branch: "main",
    started_at: "2026-03-22T22:00:00Z",
    ended_at: "2026-03-22T22:05:00Z",
    last_activity_at: "2026-03-22T22:05:00Z",
    user_messages: 1,
    assistant_messages: 1,
    tool_calls: 1,
    summary: "Investigated Codex rendering",
    summary_title: "Codex detail verification",
    first_user_message: "Verify the session detail page",
    thread_root_session_id: "session-codex",
    thread_head_session_id: "session-codex",
    thread_continuation_count: 1,
    continued_from_session_id: null,
    continuation_kind: "local",
    origin_label: "On this Mac",
    home_label: "On this Mac",
    branched_from_event_id: null,
    is_writable_head: true,
    control: {
      device_id: "cinder",
      attach_command:
        "zsh -lc 'exec longhouse-engine codex-bridge attach --session-id session-codex'",
    },
    capabilities,
    session_state: makeSessionStateFacts({
      closed: runtimeDisplay.lifecycle === "closed",
      access,
      activity,
      pendingInteraction:
        runtimeDisplay.needs_attention || runtimeDisplay.pause_request != null,
      observedAt:
        runtimeDisplay.activity_recency === "live"
          ? "2026-03-22T22:04:30Z"
          : null,
      tool: runtimeDisplay.compact_tool_label,
      sendAvailable: capabilities.reply_to_live_session_available === true,
    }),
    runtime_display: runtimeDisplay,
    timeline_card: {
      ownership: {
        label: "Managed",
        tone: "neutral",
      },
      status: {
        label: "Using Shell",
        tone: "running",
        seen_at: "2026-03-22T22:04:30Z",
        seen_at_prefix: "Updated",
      },
      border_tone: "running",
    },
    ...overrides,
  };
}

function renderSessionDetailPage() {
  const queryClient = new QueryClient({
    defaultOptions: {
      queries: { retry: false },
      mutations: { retry: false },
    },
  });

  return render(
    <QueryClientProvider client={queryClient}>
      <ConfirmProvider>
        <TestRouter initialEntries={["/timeline/session-codex"]}>
          <Routes>
            <Route path="/timeline/:sessionId" element={<SessionDetailPage />} />
            <Route path="/timeline" element={<div>Timeline</div>} />
          </Routes>
        </TestRouter>
      </ConfirmProvider>
    </QueryClientProvider>,
  );
}

function mockWorkspaceState({
  workers = [],
  session,
  model,
}: {
  session: AgentSession;
  workers?: Worker[];
  model: ReturnType<typeof buildTimelineModel>;
}) {
  workspaceMocks.useSessionWorkspace.mockImplementation(() => {
    const [selectedKey, setSelectedKey] = React.useState<string | null>(null);
    return {
      session,
      workers,
      sessionLoading: false,
      sessionError: null,
      threadSessions: [session],
      currentThreadSession: session,
      headThreadSession: session,
      isViewingHead: true,
      totalEntries: model.items.length,
      loadedEntryCount: model.items.length,
      items: model.items,
      eventsLoading: false,
      eventsError: null,
      fetchPreviousPage: vi.fn(),
      events: [],
      hasPreviousPage: false,
      isFetchingPreviousPage: false,
      abandonedEvents: 0,
      showAbandonedBranches: false,
      setShowAbandonedBranches: vi.fn(),
      selectedKey,
      selectedSelection: selectedKey
        ? (model.selectionMap.get(selectedKey) ?? null)
        : null,
      selectKey: setSelectedKey,
      handleVisibleSelectionChange: vi.fn(),
      registerTimelineList: vi.fn(),
      streamConnected: true,
    };
  });
}

beforeEach(() => {
  // jsdom has no layout engine; geometry and animation are exercised by the
  // real-browser Ledger journeys, while these tests cover session controls.
  vi.stubGlobal(
    "ResizeObserver",
    class {
      observe = vi.fn();
      disconnect = vi.fn();
    },
  );
});

afterEach(() => vi.unstubAllGlobals());

describe("SessionDetailPage", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    agentApiMocks.respondToPauseRequest.mockResolvedValue({
      status: "resolved",
      pause_request: makePauseRequest({ status: "resolved" }),
    });
    agentApiMocks.createSessionResumeIntent.mockResolvedValue({
      session_id: "session-codex",
      provider: "codex",
      machine_id: "cinder",
      machine_label: "cinder",
      cwd: "/Users/example/git/zerg",
      available: true,
      reason: null,
      argv: [
        "longhouse",
        "codex",
        "--cwd",
        "/Users/example/git/zerg",
        "--resume-session",
        "session-codex",
      ],
      command:
        "longhouse codex --cwd /Users/example/git/zerg --resume-session session-codex",
      handoff: "terminal_command",
    });
    clipboardMocks.copyToClipboard.mockResolvedValue(true);
    wallClockMocks.useWallClock.mockReturnValue(
      Date.parse("2026-03-22T22:04:30Z"),
    );
    // Default: no authenticated user (dev / auth-disabled). Individual tests
    // override with `authMocks.useAuth.mockReturnValue(...)` to opt in to a
    // real user.
    authMocks.useAuth.mockReturnValue({
      user: null,
      isAuthenticated: false,
      isLoading: false,
      login: vi.fn(),
      logout: vi.fn(),
      refreshAuth: vi.fn(),
    });
    clipboardMocks.copyToClipboard.mockResolvedValue(true);

    const session = makeSession({
      ended_at: null,
      status: "working",
      presence_state: "running",
      active_tool: "Bash",
      runtime_source: "managed_local_transport",
      confidence: "live",
      display_phase: "Running Bash",
      last_live_at: "2026-03-22T22:04:30Z",
    });
    const projectionItems: AgentSessionProjectionItem[] = [
      {
        kind: "event",
        session_id: session.id,
        timestamp: "2026-03-22T22:00:01Z",
        event: {
          id: 1,
          role: "assistant",
          content_text: "Transcript row from Codex.",
          tool_name: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          timestamp: "2026-03-22T22:00:01Z",
          in_active_context: true,
        },
      },
      {
        kind: "event",
        session_id: session.id,
        timestamp: "2026-03-22T22:00:02Z",
        event: {
          id: 2,
          role: "tool",
          content_text: null,
          tool_name: "Bash",
          tool_input_json: null,
          tool_output_text: "README.md",
          tool_call_id: null,
          timestamp: "2026-03-22T22:00:02Z",
          in_active_context: true,
        },
      },
    ];
    const model = buildTimelineModel(projectionItems);
    mockWorkspaceState({ session, model });
  });

  it("renders managed-local Codex detail with live-session controls and preserved tool inspector labels", async () => {
    const user = userEvent.setup();
    renderSessionDetailPage();

    expect(
      screen.queryByTestId("session-continuation-unavailable"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByTestId("session-sidebar-runtime"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByTestId("session-detail-header-runtime"),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("session-control-strip")).toHaveTextContent(
      "Using Shell",
    );
    expect(document.querySelector(".session-workspace-route")).toHaveClass(
      "session-workspace-route--managed",
      "session-workspace-route--tone-running",
    );
    // Drawer-only context (summary / metadata / terminal attach) is hidden by default.
    expect(screen.queryByText("Summary")).not.toBeInTheDocument();
    expect(screen.queryByText("Metadata")).not.toBeInTheDocument();
    expect(
      screen.queryByTestId("session-debug-attach"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByTestId("render-telemetry-panel"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByTestId("session-launch-profile"),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("session-chat")).toBeInTheDocument();
    expect(screen.getByTestId("session-chat")).toHaveAttribute(
      "data-disabled-reason",
      "",
    );
    expect(screen.getByTestId("session-chat")).toHaveAttribute(
      "data-launch-command",
      "",
    );
    expect(screen.getByText("Transcript row from Codex.")).toBeInTheDocument();

    await openInfoDrawer(user);
    const drawer = screen.getByTestId("session-info-drawer");
    const summaryTitle = screen.getByText("Summary");
    const metadataTitle = screen.getByText("Metadata");
    expect(drawer).toContainElement(summaryTitle);
    expect(drawer).toContainElement(metadataTitle);
    expect(
      summaryTitle.compareDocumentPosition(metadataTitle) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();

    openWork();
    const toolLabel = screen.getByText("Shell");
    const toolRow = toolLabel.closest('[role="button"]');
    if (!(toolRow instanceof HTMLElement)) {
      throw new Error("Expected the tool label to live inside a clickable row");
    }

    await user.click(toolRow);

    // Inline-expanded detail shows an 'output' label (lowercased in the
    // redesigned timeline). The old right-rail inspector with its 'Status'
    // meta-list is gone.
    expect(screen.getByText("output")).toBeInTheDocument();
  });

  it("does not render HEAD as branch metadata", async () => {
    const user = userEvent.setup();
    const session = makeSession({ git_branch: "HEAD" });
    mockWorkspaceState({ session, model: buildTimelineModel([]) });

    renderSessionDetailPage();
    await openInfoDrawer(user);

    expect(screen.getByText("Metadata")).toBeInTheDocument();
    expect(screen.queryByText("Branch")).not.toBeInTheDocument();
    expect(screen.queryByText("HEAD")).not.toBeInTheDocument();
  });

  it("offers ended Helm Resume as a terminal command handoff", async () => {
    const user = userEvent.setup();
    const base = makeSession({
      runtime_display: makeRuntimeDisplay({
        lifecycle: "closed",
        state: "completed",
        is_live: false,
        is_executing: false,
        activity_recency: "stale",
        terminal_reason: "provider_exit",
      }),
    });
    const session = {
      ...base,
      session_state: {
        ...base.session_state,
        mode: "helm" as const,
        control: {
          ...base.session_state.control,
          ownership: "owned" as const,
          connection: "disconnected" as const,
          actions: {
            ...base.session_state.control.actions,
            resume: { state: "available" as const },
          },
        },
      },
    };
    mockWorkspaceState({ session, model: buildTimelineModel([]) });

    renderSessionDetailPage();
    await user.click(screen.getByTestId("session-resume-button"));

    expect(agentApiMocks.createSessionResumeIntent).toHaveBeenCalledWith(
      "session-codex",
    );
    expect(screen.getByTestId("resume-session-modal")).toHaveTextContent(
      "Resume on cinder",
    );
    expect(screen.getByTestId("resume-session-command")).toHaveTextContent(
      "longhouse codex --cwd /Users/example/git/zerg --resume-session session-codex",
    );
    await user.click(screen.getByRole("button", { name: "Copy command" }));
    expect(clipboardMocks.copyToClipboard).toHaveBeenCalledWith(
      "longhouse codex --cwd /Users/example/git/zerg --resume-session session-codex",
    );
  });

  it("Done closes a Console session and leaves an empty pane beside the rail", async () => {
    const user = userEvent.setup();
    const navigate = vi.fn();
    const navigateSpy = vi.spyOn(reactRouter, "useNavigate").mockReturnValue(navigate);
    agentApiMocks.setSessionDone.mockResolvedValue(undefined);
    const base = makeSession({ ended_at: null, status: "idle" });
    const session = {
      ...base,
      session_state: makeSessionStateFacts({ mode: "console", activity: "quiescent", access: "live_control" }),
    };
    mockWorkspaceState({ session, model: buildTimelineModel([]) });

    renderSessionDetailPage();
    await user.click(screen.getByRole("button", { name: "Done" }));

    expect(agentApiMocks.setSessionDone).toHaveBeenCalledWith("session-codex", true, null, undefined);
    await waitFor(() =>
      expect(navigate).toHaveBeenCalledWith("/timeline/done", { replace: true, state: { from: "/timeline" } }),
    );
    navigateSpy.mockRestore();
  });

  it("Undo after Done reopens the session and brings it back into the main pane", async () => {
    const user = userEvent.setup();
    const navigate = vi.fn();
    const navigateSpy = vi.spyOn(reactRouter, "useNavigate").mockReturnValue(navigate);
    agentApiMocks.setSessionDone.mockResolvedValue(undefined);
    const base = makeSession({ ended_at: null, status: "idle" });
    const session = {
      ...base,
      session_state: makeSessionStateFacts({ mode: "console", activity: "quiescent", access: "live_control" }),
    };
    mockWorkspaceState({ session, model: buildTimelineModel([]) });
    const toastMock = vi.mocked(toast);
    toastMock.mockClear();

    renderSessionDetailPage();
    await user.click(screen.getByRole("button", { name: "Done" }));
    await waitFor(() =>
      expect(navigate).toHaveBeenCalledWith("/timeline/done", { replace: true, state: { from: "/timeline" } }),
    );

    const renderToast = toastMock.mock.calls.find(([arg]) => typeof arg === "function")?.[0] as
      | ((t: { id: string }) => React.ReactElement)
      | undefined;
    expect(renderToast).toBeDefined();
    const toastView = render(renderToast!({ id: "toast-1" }));
    await user.click(toastView.getByRole("button", { name: "Undo" }));

    expect(navigate).toHaveBeenCalledWith("/timeline/session-codex", {
      replace: true,
      state: { from: "/timeline" },
    });
    await waitFor(() => expect(agentApiMocks.setSessionDone).toHaveBeenCalledWith("session-codex", false, null, undefined));
    navigateSpy.mockRestore();
  });

  it("lists past subagents in session details, and nowhere in the header", async () => {
    const user = userEvent.setup();
    mockWorkspaceState({
      session: makeSession(), model: buildTimelineModel([]),
      workers: [{ key: "done", title: "Audit fixtures", depth: 0, status: "done" }],
    });
    renderSessionDetailPage();
    expect(screen.queryByRole("button", { name: /Subagents/ })).toBeNull();
    await user.click(screen.getByTestId("session-overflow-menu"));
    await user.click(screen.getByTestId("session-info-button"));
    expect(screen.getByText("Audit fixtures")).toBeVisible();
  });

  it.each([["running", false], ["done", true]] as const)("a bare count of agents beside a %s listed one: shown %s", (status, shown) => {
    mockWorkspaceState({
      session: makeSession({ pending_background_agent_count: 2 }), model: buildTimelineModel([]),
      workers: [{ key: "a", title: "Audit fixtures", depth: 0, status }],
    });
    renderSessionDetailPage();
    expect(Boolean(screen.queryByText(/2 agents running/))).toBe(shown);
  });

  describe("deleting a session", () => {
    async function openDeleteConfirm(user: ReturnType<typeof userEvent.setup>) {
      mockWorkspaceState({ session: makeSession(), model: buildTimelineModel([]) });
      renderSessionDetailPage();
      await user.click(screen.getByTestId("session-overflow-menu"));
      await user.click(screen.getByTestId("session-delete-menu-item"));
    }

    it("asks first, says it is permanent, and calls the delete route on confirm", async () => {
      const user = userEvent.setup();
      userDataMocks.deleteSession.mockResolvedValue({
        session_id: "session-codex",
        already_deleted: false,
        complete: true,
        partial: [],
        tiers: [],
      });
      await openDeleteConfirm(user);

      expect(userDataMocks.deleteSession).not.toHaveBeenCalled();
      expect(screen.getByText("Delete this session permanently?")).toBeInTheDocument();
      expect(screen.getByText(/It cannot be undone/)).toBeInTheDocument();
      await user.click(screen.getByRole("button", { name: "Delete session" }));

      await waitFor(() => expect(userDataMocks.deleteSession).toHaveBeenCalledWith("session-codex"));
      await waitFor(() => expect(toast.success).toHaveBeenCalledWith("Session deleted"));
    });

    it("does nothing when the person keeps the session", async () => {
      const user = userEvent.setup();
      await openDeleteConfirm(user);
      await user.click(screen.getByRole("button", { name: "Keep" }));
      expect(userDataMocks.deleteSession).not.toHaveBeenCalled();
    });

    it("says so when some data was left behind instead of claiming success", async () => {
      const user = userEvent.setup();
      userDataMocks.deleteSession.mockResolvedValue({
        session_id: "session-codex",
        already_deleted: false,
        complete: false,
        partial: ["search index not emptied"],
        tiers: [],
      });
      await openDeleteConfirm(user);
      await user.click(screen.getByRole("button", { name: "Delete session" }));

      await waitFor(() =>
        expect(toast.error).toHaveBeenCalledWith(expect.stringContaining("search index not emptied")),
      );
      expect(toast.success).not.toHaveBeenCalledWith("Session deleted");
    });
  });

  describe("branching an ended Helm session", () => {
    function endedHelmSession(branch: { state: "available" | "unavailable"; reason?: string }) {
      const base = makeSession({
        runtime_display: makeRuntimeDisplay({
          lifecycle: "closed",
          state: "completed",
          is_live: false,
          is_executing: false,
          activity_recency: "stale",
          terminal_reason: "provider_exit",
        }),
      });
      return {
        ...base,
        session_state: {
          ...base.session_state,
          mode: "helm" as const,
          run: {
            ...base.session_state.run,
            lifecycle: "ended" as const,
            ended_at: "2026-04-15T16:12:00Z",
          },
          control: {
            ...base.session_state.control,
            ownership: "owned" as const,
            connection: "disconnected" as const,
            actions: {
              ...base.session_state.control.actions,
              resume: { state: "available" as const },
              branch,
            },
          },
        },
      };
    }

    it("keeps the Run ended notice a strip and opens the prompt in a sheet", () => {
      mockWorkspaceState({
        session: endedHelmSession({ state: "available" }),
        model: buildTimelineModel([]),
      });

      renderSessionDetailPage();

      const notice = screen.getByTestId("session-chat");
      expect(within(notice).getByTestId("session-resume-button")).toBeInTheDocument();
      // No form in the dock: on a phone it pushed the transcript off screen.
      expect(within(notice).queryByTestId("branch-session-card")).not.toBeInTheDocument();
      fireEvent.click(within(notice).getByTestId("session-branch-open"));
      const sheet = screen.getByTestId("session-branch-modal");
      expect(within(sheet).getByTestId("branch-session-card")).toBeInTheDocument();
      expect(within(sheet).getByTestId("branch-session-input")).toBeInTheDocument();
    });

    it("stays out of the way when the provider cannot fork", () => {
      mockWorkspaceState({
        session: endedHelmSession({ state: "unavailable", reason: "fork_unsupported" }),
        model: buildTimelineModel([]),
      });

      renderSessionDetailPage();

      const notice = screen.getByTestId("session-chat");
      expect(within(notice).getByTestId("session-resume-button")).toBeInTheDocument();
      expect(screen.queryByTestId("branch-session-unavailable")).not.toBeInTheDocument();
      expect(screen.queryByTestId("branch-session-card")).not.toBeInTheDocument();
    });

    it("says why a session that ran with approvals cannot be branched", () => {
      mockWorkspaceState({
        session: endedHelmSession({ state: "unavailable", reason: "permission_mode_unsupported" }),
        model: buildTimelineModel([]),
      });

      renderSessionDetailPage();

      const notice = screen.getByTestId("session-chat");
      expect(within(notice).getByTestId("branch-session-unavailable")).toBeInTheDocument();
    });
  });

  it("keeps terminal attach in the terminal section when control is offline", async () => {
    const user = userEvent.setup();
    const session = makeSession({
      ended_at: null,
      status: "working",
      presence_state: "running",
      active_tool: "Bash",
      runtime_source: "managed_local_transport",
      confidence: "live",
      display_phase: "Running Bash",
      last_live_at: "2026-03-22T22:04:30Z",
      capabilities: makeCapabilities({
        live_control_available: false,
        host_reattach_available: true,
        reply_to_live_session_available: false,
        composer_disabled_reason:
          "Longhouse isn't attached to this session. Reattach to steer it from here.",
      }),
    });
    const model = buildTimelineModel([
      {
        kind: "event",
        session_id: session.id,
        timestamp: "2026-03-22T22:00:01Z",
        event: {
          id: 1,
          role: "assistant",
          content_text: "Transcript row from degraded Codex.",
          tool_name: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          timestamp: "2026-03-22T22:00:01Z",
          in_active_context: true,
        },
      },
    ]);
    mockWorkspaceState({ session, model });

    renderSessionDetailPage();
    await openInfoDrawer(user);

    expect(
      screen.queryByTestId("session-attach-callout"),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("session-debug-attach")).toHaveTextContent(
      "Terminal",
    );
    expect(screen.getByTestId("session-debug-attach")).toHaveTextContent(
      "Attach command",
    );
    expect(
      screen.getByTestId("session-debug-attach-command"),
    ).toHaveTextContent("codex-bridge attach --session-id session-codex");
    const continuationNotice = screen.getByTestId(
      "session-continuation-unavailable",
    );
    expect(continuationNotice).toHaveTextContent("Reattach");
    expect(screen.getByTestId("session-chat")).toHaveAttribute(
      "data-disabled-reason",
      "Longhouse isn't attached to this session. Reattach to steer it from here.",
    );
  });

  it("keeps the readouts closed by default and remembers the toggle per device", async () => {
    window.localStorage.removeItem("longhouse.session.readouts");
    const user = userEvent.setup();
    const session = makeSession();
    mockWorkspaceState({ session, model: buildTimelineModel([]) });

    const first = renderSessionDetailPage();
    expect(screen.queryByTestId("session-readout-rail")).not.toBeInTheDocument();
    await user.click(screen.getByTestId("session-readouts-toggle"));
    expect(screen.getByTestId("session-readout-rail")).toBeInTheDocument();
    expect(window.localStorage.getItem("longhouse.session.readouts")).toBe("true");
    first.unmount();

    renderSessionDetailPage();
    expect(screen.getByTestId("session-readout-rail")).toBeInTheDocument();
    window.localStorage.removeItem("longhouse.session.readouts");
  });

  it("reads the session's own counts in the meta line, as plain text", () => {
    const session = makeSession({ user_messages: 12, assistant_messages: 17, tool_calls: 85 });
    mockWorkspaceState({ session, model: buildTimelineModel([]) });

    renderSessionDetailPage();

    const identity = screen.getByTestId("session-identity");
    expect(identity).toHaveTextContent("29 msgs");
    expect(identity).toHaveTextContent("85 tools");
    expect(identity.querySelector(".instrument-nixie")).toBeNull();
  });

  it("does not offer remote Helm launch from a session detail", () => {
    const session = makeSession();
    mockWorkspaceState({ session, model: buildTimelineModel([]) });

    renderSessionDetailPage();

    expect(
      screen.queryByTestId("session-continue-button"),
    ).not.toBeInTheDocument();
  });

  it("closes the transcript with the call that runs, and opens its whole command", () => {
    vi.useFakeTimers();
    try {
      vi.setSystemTime(new Date("2026-03-22T22:04:30Z"));
      const session = makeSession({
        ended_at: null,
        status: "working",
        presence_state: "running",
        active_tool: "Bash",
        runtime_source: "managed_local_transport",
        confidence: "live",
        display_phase: "Running Bash",
        last_live_at: "2026-03-22T22:04:30Z",
      });
      const model = buildTimelineModel([
        {
          kind: "event",
          session_id: session.id,
          timestamp: "2026-03-22T22:04:00Z",
          event: {
            id: 1,
            role: "assistant",
            content_text: null,
            tool_name: "Bash",
            tool_input_json: { command: "git status --short" },
            ...servedShellText({ command: "git status --short" }),
            tool_output_text: null,
            tool_call_id: "tc-pending",
            tool_call_state: "running",
            timestamp: "2026-03-22T22:04:00Z",
            in_active_context: true,
          },
        },
      ]);

      mockWorkspaceState({ session, model });
      renderSessionDetailPage();

      expect(screen.getByTestId("session-control-strip")).toHaveTextContent(
        "Using Shell",
      );

      // Scoped to the transcript rows — the readout rail (which lives inside
      // the transcript scroller) also renders the bare tool name ("Bash") in
      // its "Waiting on" capsule, so a list-wide query is ambiguous.
      const transcriptList = screen
        .getByTestId("session-timeline-list")
        .querySelector<HTMLElement>(".timeline-pane__rows");
      if (!transcriptList) throw new Error("Expected transcript rows");

      const line = within(transcriptList).getByTestId("session-live-line");
      expect(line).toHaveTextContent("$git status --short");
      expect(within(line).getByTestId("session-live-clock")).toHaveTextContent("0:30");
      expect(within(transcriptList).queryByTestId("session-work-row")).toBeNull();

      fireEvent.click(within(line).getByRole("button", { expanded: false }));
      expect(within(line).getByTestId("session-live-detail")).toHaveTextContent("$ git status --short");
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps backend runtime display detail canonical when pending tool rows exist", () => {
    const session = makeSession({
      ended_at: null,
      status: "working",
      presence_state: "blocked",
      active_tool: "AskUserQuestion",
      runtime_source: "managed_local_transport",
      confidence: "live",
      display_phase: "Blocked AskUserQuestion",
      last_live_at: "2026-03-22T22:04:30Z",
      runtime_display: makeRuntimeDisplay({
        state: "blocked",
        tone: "blocked",
        headline: "Needs permission",
        detail: "Approval needed • AskUserQuestion",
        phase_label: "Blocked on AskUserQuestion",
        compact_tool_label: "AskUserQuestion",
        is_executing: true,
        needs_attention: true,
      }),
    });
    const model = buildTimelineModel([
      {
        kind: "event",
        session_id: session.id,
        timestamp: "2026-03-22T22:04:00Z",
        event: {
          id: 1,
          role: "assistant",
          content_text: null,
          tool_name: "AskUserQuestion",
          tool_input_json: {
            question: "Which path?",
            choices: ["A", "B"],
          },
          tool_output_text: null,
          tool_call_id: "tc-pending-ask",
          timestamp: "2026-03-22T22:04:00Z",
          in_active_context: true,
        },
      },
    ]);

    mockWorkspaceState({ session, model });
    renderSessionDetailPage();

    const strip = screen.getByTestId("session-control-strip");
    expect(strip).toHaveTextContent("Needs your answer");
    expect(strip).not.toHaveTextContent("Running AskUserQuestion");
  });

  it("renders the backend launch lifecycle pending state", () => {
    const session = makeSession({
      ended_at: null,
      session_state: makeSessionStateFacts({
        access: null,
        mode: "helm",
        launchState: "dispatched",
        launchErrorMessage: "transport timed out",
      }),
    });

    mockWorkspaceState({ session, model: buildTimelineModel([]) });
    renderSessionDetailPage();

    const banner = screen.getByTestId("launch-pending-banner");
    expect(banner).toHaveTextContent("Starting session on cinder");
    expect(banner).toHaveTextContent("waiting for the machine to confirm");
    expect(
      screen.queryByTestId("launch-failed-banner"),
    ).not.toBeInTheDocument();
  });

  it("renders the backend launch lifecycle failure reason", () => {
    const session = makeSession({
      ended_at: "2026-03-22T22:05:00Z",
      session_state: makeSessionStateFacts({
        access: null,
        mode: "helm",
        launchState: "abandoned",
        launchErrorCode: "launch_timeout",
        launchErrorMessage:
          "Machine Agent did not report back before lease expired",
      }),
    });

    mockWorkspaceState({ session, model: buildTimelineModel([]) });
    renderSessionDetailPage();

    const banner = screen.getByTestId("launch-failed-banner");
    expect(banner).toHaveTextContent("Launch failed");
    expect(banner).toHaveTextContent("launch_timeout");
    expect(banner).toHaveTextContent(
      "Machine Agent did not report back before lease expired",
    );
    expect(
      screen.queryByTestId("launch-pending-banner"),
    ).not.toBeInTheDocument();
  });

  it("surfaces a loud banner when the host machine's transcript sync is broken", () => {
    const session = makeSession({
      ended_at: null,
      sync_warning: {
        status: "broken",
        device_id: "cube-ws",
        headline: "Transcript sync broken on cube-ws",
        detail: "Source upload state unavailable",
      },
    });

    mockWorkspaceState({ session, model: buildTimelineModel([]) });
    renderSessionDetailPage();

    const banner = screen.getByTestId("session-sync-warning-banner");
    expect(banner).toHaveTextContent("Sync broken");
    expect(banner).toHaveTextContent("Transcript sync broken on cube-ws");
    expect(banner).toHaveTextContent("Source upload state unavailable");
  });

  it("marks unresolved ended-session tool calls as dropped in both row and inspector", () => {
    const session = makeSession({
      ended_at: "2026-03-22T22:05:00Z",
      status: "completed",
      presence_state: "idle",
      active_tool: null,
      runtime_source: "managed_local_transport",
      confidence: "stale",
      display_phase: "Completed",
      last_live_at: "2026-03-22T22:05:00Z",
    });
    const model = buildTimelineModel([
      {
        kind: "event",
        session_id: session.id,
        timestamp: "2026-03-22T22:04:00Z",
        event: {
          id: 1,
          role: "assistant",
          content_text: null,
          tool_name: "Bash",
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: "tc-dropped",
          tool_call_state: "dropped",
          timestamp: "2026-03-22T22:04:00Z",
          in_active_context: true,
        },
      },
    ]);

    mockWorkspaceState({ session, model });
    renderSessionDetailPage();

    {
      openWork();
      const label = screen.getByText("Shell");
      const row = label.closest('[data-row-kind="tool"]');
      expect(row).toHaveTextContent("dropped");
    }

    const toolLabel = screen.getByText("Shell");
    const toolRow = toolLabel.closest('[role="button"]');
    if (!(toolRow instanceof HTMLElement)) {
      throw new Error("Expected the tool label to live inside a clickable row");
    }

    fireEvent.click(toolRow);

    const row = screen.getByText("Shell").closest('[data-row-kind="tool"]');
    expect(row).not.toBeNull();
    expect(row).toHaveTextContent(
      "Tool call dropped. No result was ever recorded.",
    );
    expect(row).not.toHaveTextContent("Result not recorded yet.");
  });

  it("keeps the failure note under a failed plan call's steps", () => {
    const session = makeSession({
      ended_at: "2026-03-22T22:05:00Z",
      status: "completed",
      presence_state: "idle",
      active_tool: null,
      runtime_source: "managed_local_transport",
      confidence: "stale",
      display_phase: "Completed",
      last_live_at: "2026-03-22T22:05:00Z",
    });
    const model = buildTimelineModel([
      {
        kind: "event",
        session_id: session.id,
        timestamp: "2026-03-22T22:04:00Z",
        event: {
          id: 1,
          role: "assistant",
          content_text: null,
          tool_name: "update_steps",
          tool_input_json: { steps: [{ title: "Build the index", status: "in_progress" }] },
          tool_output_text: null,
          tool_call_id: "tc-plan",
          tool_call_state: "failed",
          timestamp: "2026-03-22T22:04:00Z",
          in_active_context: true,
        },
      },
    ]);

    mockWorkspaceState({ session, model });
    renderSessionDetailPage();
    openWork();

    const toolRow = screen.getAllByText(/plan/i)
      .map((label) => label.closest('[data-row-kind="tool"] [role="button"], [data-row-kind="tool"][role="button"]'))
      .find((row): row is HTMLElement => row instanceof HTMLElement);
    if (!toolRow) throw new Error("Expected a clickable plan row");
    fireEvent.click(toolRow);

    const row = toolRow.closest('[data-row-kind="tool"]');
    expect(row).not.toBeNull();
    expect(within(row as HTMLElement).getByTestId("tool-plan-steps")).toHaveTextContent("Build the index");
    expect(row).toHaveTextContent("The tool failed without recording any output.");
  });

  it("keeps managed waiting states explicit in the dock", () => {
    const session = makeSession({
      ended_at: null,
      status: "idle",
      presence_state: "needs_user",
      active_tool: null,
      runtime_source: "managed_local_transport",
      confidence: "live",
      display_phase: "Idle",
      last_live_at: "2026-03-22T22:04:30Z",
      runtime_display: makeRuntimeDisplay({
        state: "needs_user",
        tone: "idle",
        headline: "Idle",
        detail: "Waiting for next prompt",
        phase_label: "Idle",
        compact_tool_label: null,
        is_live: false,
        is_executing: false,
        is_idle: true,
      }),
    });
    const model = buildTimelineModel([
      {
        kind: "event",
        session_id: session.id,
        timestamp: "2026-03-22T22:00:01Z",
        event: {
          id: 1,
          role: "assistant",
          content_text: "Need one follow-up from the user.",
          tool_name: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          timestamp: "2026-03-22T22:00:01Z",
          in_active_context: true,
        },
      },
    ]);

    workspaceMocks.useSessionWorkspace.mockImplementation(() => {
      const [selectedKey, setSelectedKey] = React.useState<string | null>(null);
      return {
        session,
        sessionLoading: false,
        sessionError: null,
        threadSessions: [session],
        currentThreadSession: session,
        headThreadSession: session,
        isViewingHead: true,
        totalEntries: model.items.length,
        loadedEntryCount: model.items.length,
        items: model.items,
        eventsLoading: false,
        eventsError: null,
        fetchPreviousPage: vi.fn(),
        events: [],
        hasPreviousPage: false,
        isFetchingPreviousPage: false,
        abandonedEvents: 0,
        showAbandonedBranches: false,
        setShowAbandonedBranches: vi.fn(),
        selectedKey,
        selectedSelection: selectedKey
          ? (model.selectionMap.get(selectedKey) ?? null)
          : null,
        selectKey: setSelectedKey,
        handleVisibleSelectionChange: vi.fn(),
        registerTimelineList: vi.fn(),
      };
    });

    renderSessionDetailPage();

    expect(
      screen.queryByTestId("session-sidebar-runtime"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByTestId("session-detail-header-runtime"),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("session-control-strip")).toHaveTextContent(
      "Idle",
    );
  });

  it("renders an answerable provider pause request and posts selected answers", async () => {
    const user = userEvent.setup();
    const pauseRequest = makePauseRequest();
    const session = makeSession({
      ended_at: null,
      status: "idle",
      presence_state: "needs_user",
      active_tool: null,
      runtime_source: "managed_local_transport",
      confidence: "live",
      display_phase: "Needs answer",
      last_live_at: "2026-03-22T22:04:30Z",
      runtime_display: makeRuntimeDisplay({
        state: "needs_user",
        tone: "blocked",
        headline: "Needs answer",
        detail: "Question waiting",
        phase_label: "Needs answer",
        compact_tool_label: null,
        is_live: false,
        is_executing: false,
        is_idle: false,
        needs_attention: true,
        pause_request: pauseRequest,
      }),
    });

    mockWorkspaceState({ session, model: buildTimelineModel([]) });
    renderSessionDetailPage();

    expect(screen.getByTestId("session-control-strip")).toHaveTextContent(
      "Needs your answer",
    );
    expect(screen.getByTestId("session-pause-panel")).toHaveTextContent(
      "Choose storage",
    );
    expect(screen.getByTestId("session-pause-panel")).toHaveTextContent(
      "Which storage backend should I use?",
    );
    expect(screen.getByTestId("session-chat")).toHaveAttribute(
      "data-disabled-reason",
      "Answer the provider question above before sending another prompt.",
    );

    await user.click(screen.getByLabelText(/SQLite/));
    await user.click(screen.getByRole("button", { name: /Send answer/ }));

    await waitFor(() => {
      expect(agentApiMocks.respondToPauseRequest).toHaveBeenCalledWith(
        "session-codex",
        "pause-1",
        expect.objectContaining({
          decision: "answer",
          answers: { storage: ["SQLite"] },
          message: "Storage: SQLite",
        }),
      );
    });
    expect(
      agentApiMocks.respondToPauseRequest.mock.calls.at(-1)?.[2],
    ).not.toHaveProperty("content");
  });

  it("posts multi-select pause answers as arrays", async () => {
    const user = userEvent.setup();
    const pauseRequest = makePauseRequest({
      questions: [
        {
          id: "checks",
          header: "Checks",
          question: "Which checks should I run?",
          multi_select: true,
          options: [
            { label: "Lint", description: "Run lint." },
            { label: "Tests", description: "Run tests." },
          ],
        },
      ],
    });
    const session = makeSession({
      ended_at: null,
      runtime_display: makeRuntimeDisplay({
        state: "needs_user",
        tone: "blocked",
        headline: "Needs answer",
        detail: "Question waiting",
        phase_label: "Needs answer",
        needs_attention: true,
        pause_request: pauseRequest,
      }),
    });

    mockWorkspaceState({ session, model: buildTimelineModel([]) });
    renderSessionDetailPage();

    await user.click(screen.getByLabelText(/Lint/));
    await user.click(screen.getByLabelText(/Tests/));
    await user.click(screen.getByRole("button", { name: /Send answer/ }));

    await waitFor(() => {
      expect(agentApiMocks.respondToPauseRequest).toHaveBeenCalledWith(
        "session-codex",
        "pause-1",
        expect.objectContaining({
          decision: "answer",
          answers: { checks: ["Lint", "Tests"] },
          message: "Checks: Lint, Tests",
        }),
      );
    });
    expect(
      agentApiMocks.respondToPauseRequest.mock.calls.at(-1)?.[2],
    ).not.toHaveProperty("content");
  });

  it("posts freeform pause answers as content when no questions are available", async () => {
    const user = userEvent.setup();
    const pauseRequest = makePauseRequest({
      title: "Need details",
      questions: [],
    });
    const session = makeSession({
      ended_at: null,
      runtime_display: makeRuntimeDisplay({
        state: "needs_user",
        tone: "blocked",
        headline: "Needs answer",
        detail: "Question waiting",
        phase_label: "Needs answer",
        needs_attention: true,
        pause_request: pauseRequest,
      }),
    });

    mockWorkspaceState({ session, model: buildTimelineModel([]) });
    renderSessionDetailPage();

    await user.type(screen.getByLabelText("Answer"), "Use the webhook path.");
    await user.click(screen.getByRole("button", { name: /Send answer/ }));

    await waitFor(() => {
      expect(agentApiMocks.respondToPauseRequest).toHaveBeenCalledWith(
        "session-codex",
        "pause-1",
        expect.objectContaining({
          decision: "answer",
          answers: null,
          content: "Use the webhook path.",
          message: "Use the webhook path.",
        }),
      );
    });
  });

  it("posts cancel for pause request cancellation", async () => {
    const user = userEvent.setup();
    const pauseRequest = makePauseRequest();
    const session = makeSession({
      ended_at: null,
      runtime_display: makeRuntimeDisplay({
        state: "needs_user",
        tone: "blocked",
        headline: "Needs answer",
        detail: "Question waiting",
        phase_label: "Needs answer",
        needs_attention: true,
        pause_request: pauseRequest,
      }),
    });

    mockWorkspaceState({ session, model: buildTimelineModel([]) });
    renderSessionDetailPage();

    await user.click(screen.getByRole("button", { name: /Cancel/ }));

    await waitFor(() => {
      expect(agentApiMocks.respondToPauseRequest).toHaveBeenCalledWith(
        "session-codex",
        "pause-1",
        expect.objectContaining({
          decision: "cancel",
          answers: null,
          content: null,
        }),
      );
    });
  });

  it("surfaces pause response errors without crashing", async () => {
    const user = userEvent.setup();
    agentApiMocks.respondToPauseRequest.mockRejectedValueOnce(
      new Error("Request already resolved"),
    );
    const pauseRequest = makePauseRequest();
    const session = makeSession({
      ended_at: null,
      runtime_display: makeRuntimeDisplay({
        state: "needs_user",
        tone: "blocked",
        headline: "Needs answer",
        detail: "Question waiting",
        phase_label: "Needs answer",
        needs_attention: true,
        pause_request: pauseRequest,
      }),
    });

    mockWorkspaceState({ session, model: buildTimelineModel([]) });
    renderSessionDetailPage();

    await user.click(screen.getByLabelText(/SQLite/));
    await user.click(screen.getByRole("button", { name: /Send answer/ }));

    expect(
      await screen.findByText("Request already resolved"),
    ).toBeInTheDocument();
  });

  it("refreshes the session after a refused answer, as iOS does, so a resolved request can leave", async () => {
    const user = userEvent.setup();
    const invalidate = vi.spyOn(QueryClient.prototype, "invalidateQueries");
    agentApiMocks.respondToPauseRequest.mockRejectedValueOnce(
      new Error("Request already resolved"),
    );
    const session = makeSession({
      ended_at: null,
      runtime_display: makeRuntimeDisplay({
        state: "needs_user",
        tone: "blocked",
        headline: "Needs answer",
        detail: "Question waiting",
        phase_label: "Needs answer",
        needs_attention: true,
        pause_request: makePauseRequest(),
      }),
    });

    mockWorkspaceState({ session, model: buildTimelineModel([]) });
    renderSessionDetailPage();
    invalidate.mockClear();

    await user.click(screen.getByLabelText(/SQLite/));
    await user.click(screen.getByRole("button", { name: /Send answer/ }));

    await screen.findByText("Request already resolved");
    expect(invalidate).toHaveBeenCalledWith({
      queryKey: ["agent-session-workspace", "session-codex"],
    });
    invalidate.mockRestore();
  });


  it("does not let a failed run's terminal-only request block resume", () => {
    const pauseRequest = makePauseRequest({ can_respond: false });
    const session = makeSession({
      runtime_display: makeRuntimeDisplay({
        state: "blocked",
        tone: "blocked",
        headline: "Run failed",
        detail: "Earlier run failed",
        phase_label: "Run failed",
        compact_tool_label: null,
        is_live: false,
        is_executing: false,
        is_idle: false,
        needs_attention: false,
        activity_recency: "stale",
        terminal_reason: "provider_exit",
        pause_request: pauseRequest,
      }),
    });
    session.session_state.pending_interaction!.can_respond = false;
    session.session_state.run = { lifecycle: "ended", end_reason: "run_failed" };
    session.session_state.presentation.primary = {
      key: "ended",
      label: "Run failed",
      tone: "blocked",
      observed_at: null,
    };
    session.session_state.control.actions.resume = { state: "available" };
    mockWorkspaceState({ session, model: buildTimelineModel([]) });

    renderSessionDetailPage();

    expect(screen.queryByTestId("session-pause-panel")).not.toBeInTheDocument();
    expect(screen.getByTestId("session-resume-button")).toBeInTheDocument();
    expect(screen.getByTestId("session-chat")).not.toHaveAttribute(
      "data-disabled-reason",
      "Answer the provider question in the terminal before sending another prompt.",
    );
  });

  it("renders non-answerable provider pause requests as terminal-only", () => {
    const pauseRequest = makePauseRequest({
      can_respond: false,
      summary: "Question waiting in terminal",
    });
    const session = makeSession({
      ended_at: null,
      status: "idle",
      presence_state: "needs_user",
      active_tool: null,
      runtime_source: "managed_local_transport",
      confidence: "live",
      display_phase: "Needs answer",
      last_live_at: "2026-03-22T22:04:30Z",
      runtime_display: makeRuntimeDisplay({
        state: "needs_user",
        tone: "blocked",
        headline: "Needs answer",
        detail: "Question waiting in terminal",
        phase_label: "Needs answer",
        needs_attention: true,
        pause_request: pauseRequest,
      }),
    });

    mockWorkspaceState({ session, model: buildTimelineModel([]) });
    renderSessionDetailPage();

    expect(screen.getByTestId("session-pause-panel")).toHaveTextContent(
      "Question waiting in terminal",
    );
    expect(
      screen.queryByRole("button", { name: /Send answer/ }),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("session-chat")).toHaveAttribute(
      "data-disabled-reason",
      "Answer the provider question in the terminal before sending another prompt.",
    );
  });

  it("does not render a disabled freeform field for read-only optionless questions", () => {
    const pauseRequest = makePauseRequest({
      can_respond: false,
      title: "Claude needs an answer",
      summary: "Answer this in the original terminal.",
      questions: [
        {
          id: "terminal_answer",
          header: null,
          question:
            "Claude is waiting for an interactive answer in the terminal.",
          multi_select: false,
          options: [],
        },
      ],
    });
    const session = makeSession({
      ended_at: null,
      runtime_display: makeRuntimeDisplay({
        state: "needs_user",
        tone: "blocked",
        headline: "Needs answer",
        detail: "Answer this in the original terminal.",
        phase_label: "Needs answer",
        needs_attention: true,
        pause_request: pauseRequest,
      }),
    });

    mockWorkspaceState({ session, model: buildTimelineModel([]) });
    renderSessionDetailPage();

    const panel = screen.getByTestId("session-pause-panel");
    expect(panel).toHaveTextContent(
      "Claude is waiting for an interactive answer in the terminal.",
    );
    expect(
      panel.querySelector(".session-pause-freeform"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("textbox", { name: /Answer/ }),
    ).not.toBeInTheDocument();
  });

  it("does not promote recent transcript timestamps into live runtime tone", () => {
    const session = makeSession({
      home_label: null,
      control: null,
      ended_at: null,
      last_activity_at: "2026-03-22T22:04:29Z",
      timeline_anchor_at: "2026-03-22T22:04:29Z",
      status: null,
      presence_state: null,
      active_tool: null,
      runtime_source: null,
      confidence: null,
      display_phase: null,
      last_live_at: null,
      runtime_display: makeRuntimeDisplay({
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
        is_idle: true,
        is_managed_local_truth: false,
        has_signal: false,
        control_path: "unmanaged",
        host_state: null,
      }),
      capabilities: makeCapabilities({
        live_control_available: false,
        host_reattach_available: false,
        reply_to_live_session_available: false,
      }),
    });
    mockWorkspaceState({ session, model: buildTimelineModel([]) });

    renderSessionDetailPage();

    expect(document.querySelector(".session-workspace-route")).toHaveClass(
      "session-workspace-route--unmanaged",
      "session-workspace-route--tone-quiet",
    );
    expect(screen.getByTestId("session-control-strip")).toHaveTextContent(
      "Activity unknown",
    );
  });

  it("keeps the dock visible for searchable-only sessions and explains the search-only state", async () => {
    const session = makeSession({
      provider: "gemini",
      home_label: null,
      control: null,
      continuation_kind: "local",
      id: "session-gemini",
      ended_at: null,
      runtime_source: "progress",
      confidence: "stale",
      display_phase: "Running",
      last_live_at: "2026-03-22T22:05:00Z",
      runtime_display: makeRuntimeDisplay({
        truth_tier: "stale",
        signal_tier: "transcript_progress",
        state: null,
        tone: "inactive",
        headline: "Inactive",
        detail: null,
        phase_label: "Inactive",
        compact_tool_label: null,
        is_live: false,
        is_executing: false,
        needs_attention: false,
        is_idle: false,
        is_managed_local_truth: false,
        has_signal: true,
        control_path: "unmanaged",
        activity_recency: "stale",
        lifecycle: "open",
        host_state: "unknown",
      }),
      capabilities: makeCapabilities({
        live_control_available: false,
        host_reattach_available: false,
        reply_to_live_session_available: false,
        composer_disabled_reason:
          "This imported session is searchable, but Longhouse cannot steer it.",
      }),
    });
    const model = buildTimelineModel([
      {
        kind: "event",
        session_id: session.id,
        timestamp: "2026-03-22T22:00:01Z",
        event: {
          id: 1,
          role: "assistant",
          content_text: "Transcript row from Gemini.",
          tool_name: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          timestamp: "2026-03-22T22:00:01Z",
          in_active_context: true,
        },
      },
    ]);

    workspaceMocks.useSessionWorkspace.mockImplementation(() => {
      const [selectedKey, setSelectedKey] = React.useState<string | null>(null);
      return {
        session,
        sessionLoading: false,
        sessionError: null,
        threadSessions: [session],
        currentThreadSession: session,
        headThreadSession: session,
        isViewingHead: true,
        totalEntries: model.items.length,
        loadedEntryCount: model.items.length,
        items: model.items,
        eventsLoading: false,
        eventsError: null,
        fetchPreviousPage: vi.fn(),
        events: [],
        hasPreviousPage: false,
        isFetchingPreviousPage: false,
        abandonedEvents: 0,
        showAbandonedBranches: false,
        setShowAbandonedBranches: vi.fn(),
        selectedKey,
        selectedSelection: selectedKey
          ? (model.selectionMap.get(selectedKey) ?? null)
          : null,
        selectKey: setSelectedKey,
        handleVisibleSelectionChange: vi.fn(),
        registerTimelineList: vi.fn(),
      };
    });

    renderSessionDetailPage();

    expect(screen.getByTestId("session-chat")).toBeInTheDocument();
    const disabledReason =
      screen.getByTestId("session-chat").getAttribute("data-disabled-reason") ??
      "";
    expect(disabledReason).toBe("This imported session is searchable, but Longhouse cannot steer it.");
    expect(screen.getByTestId("session-chat")).toHaveAttribute(
      "data-launch-command",
      "",
    );
    expect(
      screen.queryByTestId("session-continuation-unavailable"),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("session-control-strip")).toHaveTextContent(
      "Search only",
    );
    expect(screen.getByTestId("session-control-strip")).toHaveTextContent(
      "Activity unknown",
    );
    expect(document.querySelector(".session-workspace-route")).toHaveClass(
      "session-workspace-route--unmanaged",
      "session-workspace-route--tone-quiet",
    );
  });

  it("shows a compact managed-launch hint for imported Codex sessions", async () => {
    const session = makeSession({
      provider: "codex",
      home_label: null,
      control: null,
      continuation_kind: "local",
      id: "session-unmanaged-codex",
      runtime_display: makeRuntimeDisplay({
        truth_tier: "stale",
        signal_tier: "transcript_progress",
        state: null,
        tone: "inactive",
        headline: "Inactive",
        detail: null,
        phase_label: "Inactive",
        compact_tool_label: null,
        is_live: false,
        is_executing: false,
        needs_attention: false,
        is_idle: false,
        is_managed_local_truth: false,
        has_signal: true,
        control_path: "unmanaged",
        activity_recency: "stale",
        lifecycle: "open",
        host_state: "unknown",
      }),
      capabilities: makeCapabilities({
        live_control_available: false,
        host_reattach_available: false,
        reply_to_live_session_available: false,
        composer_disabled_reason:
          "This imported session is searchable, but Longhouse cannot steer it.",
      }),
    });
    const model = buildTimelineModel([
      {
        kind: "event",
        session_id: session.id,
        timestamp: "2026-03-22T22:00:01Z",
        event: {
          id: 1,
          role: "assistant",
          content_text: "Transcript row from unmanaged Codex.",
          tool_name: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          timestamp: "2026-03-22T22:00:01Z",
          in_active_context: true,
        },
      },
    ]);

    workspaceMocks.useSessionWorkspace.mockImplementation(() => {
      const [selectedKey, setSelectedKey] = React.useState<string | null>(null);
      return {
        session,
        sessionLoading: false,
        sessionError: null,
        threadSessions: [session],
        currentThreadSession: session,
        headThreadSession: session,
        isViewingHead: true,
        totalEntries: model.items.length,
        loadedEntryCount: model.items.length,
        items: model.items,
        eventsLoading: false,
        eventsError: null,
        fetchPreviousPage: vi.fn(),
        events: [],
        hasPreviousPage: false,
        isFetchingPreviousPage: false,
        abandonedEvents: 0,
        showAbandonedBranches: false,
        setShowAbandonedBranches: vi.fn(),
        selectedKey,
        selectedSelection: selectedKey
          ? (model.selectionMap.get(selectedKey) ?? null)
          : null,
        selectKey: setSelectedKey,
        handleVisibleSelectionChange: vi.fn(),
        registerTimelineList: vi.fn(),
      };
    });

    const user = userEvent.setup();
    renderSessionDetailPage();
    await openInfoDrawer(user);

    expect(screen.getByTestId("session-managed-launch-hint")).toHaveTextContent(
      "Start the next Codex CLI session through Longhouse",
    );
    expect(
      screen.getByTestId("session-managed-launch-hint-command"),
    ).toHaveTextContent("longhouse codex");
    expect(screen.getByTestId("session-chat")).toHaveAttribute(
      "data-disabled-reason",
      "This imported session is searchable, but Longhouse cannot steer it.",
    );
    expect(screen.getByTestId("session-chat")).toHaveAttribute(
      "data-launch-command",
      "",
    );
    expect(
      screen.queryByTestId("session-continuation-unavailable"),
    ).not.toBeInTheDocument();
  });
});

// ---------------------------------------------------------------------------
// Header affordances
// ---------------------------------------------------------------------------

function renderSessionDetailPageAt(
  initialEntry: string,
  options: {
    session?: AgentSession;
    projectionItems?: AgentSessionProjectionItem[];
    /** Override the default return value of useAuth for this test. */
    user?: { id: number; email: string; display_name?: string | null } | null;
  } = {},
) {
  const queryClient = new QueryClient({
    defaultOptions: {
      queries: { retry: false },
      mutations: { retry: false },
    },
  });

  authMocks.useAuth.mockReturnValue({
    user:
      options.user === undefined
        ? null
        : options.user === null
          ? null
          : {
              id: options.user.id,
              email: options.user.email,
              display_name: options.user.display_name ?? null,
              avatar_url: null,
              is_active: true,
              created_at: "2026-01-01T00:00:00Z",
              last_login: null,
              role: "USER",
            },
    isAuthenticated: options.user !== null && options.user !== undefined,
    isLoading: false,
    login: vi.fn(),
    logout: vi.fn(),
    refreshAuth: vi.fn(),
  });

  const session = options.session ?? makeSession();
  const model = buildTimelineModel(options.projectionItems ?? []);
  mockWorkspaceState({ session, model });

  return render(
    <QueryClientProvider client={queryClient}>
      <ConfirmProvider>
        <TestRouter initialEntries={[initialEntry]}>
          <Routes>
            <Route path="/timeline/:sessionId" element={<SessionDetailPage />} />
            <Route path="/timeline" element={<div>Timeline</div>} />
          </Routes>
        </TestRouter>
      </ConfirmProvider>
    </QueryClientProvider>,
  );
}

describe("SessionDetailPage — header affordances", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    clipboardMocks.copyToClipboard.mockResolvedValue(true);
  });

  it("hides the Copy link button when there is no authenticated user", () => {
    renderSessionDetailPageAt("/timeline/session-codex", { user: null });
    expect(
      screen.queryByTestId("session-copy-link-button"),
    ).not.toBeInTheDocument();
  });

  it("hides the Copy link button in dev mode (user is null)", () => {
    // Same path as the null-user case — dev / auth-disabled should not show
    // a Copy link button, since there is no real user id to encode.
    renderSessionDetailPageAt("/timeline/session-codex", { user: null });
    expect(
      screen.queryByTestId("session-copy-link-button"),
    ).not.toBeInTheDocument();
  });

  it("offers no share affordance", () => {
    renderSessionDetailPageAt("/timeline/session-codex", {
      user: { id: 1, email: "david@example.com", display_name: "David Rose" },
    });
    expect(
      screen.queryByRole("button", { name: /copy link/i }),
    ).not.toBeInTheDocument();
  });

  it("shows where a branch came from, from the moment it exists", () => {
    // The live thread edge is written at create time, so this must not wait
    // for the branch's first transcript to ship. A relationship that appears
    // only after the first output is invisible for the whole window a user
    // spends watching the branch start.
    renderSessionDetailPageAt("/timeline/session-codex", {
      session: makeSession({
        continuation_kind: "fork",
        continued_from_session_id: "session-parent",
      }),
    });
    expect(screen.getByText("Forked from an earlier session")).toBeVisible();
    expect(screen.getByRole("button", { name: "View original" })).toBeVisible();
  });

  it("does not claim parentage for an ordinary session", () => {
    renderSessionDetailPageAt("/timeline/session-codex", {
      session: makeSession({
        continuation_kind: null,
        continued_from_session_id: null,
      }),
    });
    expect(
      screen.queryByTestId("session-branched-from"),
    ).not.toBeInTheDocument();
  });

  it("omits the redundant top-right header pill when live and plumbing is healthy", () => {
    const now = Date.parse("2026-03-22T22:04:30Z");
    vi.useFakeTimers();
    vi.setSystemTime(now);
    try {
      const liveFacts = makeSessionStateFacts({
        access: "live_control",
        activity: "thinking",
        observedAt: new Date(now - 10_000).toISOString(),
        activityValidUntil: new Date(now + 60_000).toISOString(),
      });
      liveFacts.host.state = "online";
      renderSessionDetailPageAt("/timeline/session-codex", {
        session: makeSession({
          ended_at: null,
          capabilities: makeCapabilities({
            live_control_available: true,
            reply_to_live_session_available: true,
          }),
          session_state: liveFacts,
        }),
      });
      expect(screen.queryByTestId("session-header-state")).not.toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps status out of the header when host plumbing is degraded", () => {
    const now = Date.parse("2026-03-22T22:04:30Z");
    const liveFacts = makeSessionStateFacts({
      access: "live_control",
      activity: "thinking",
      observedAt: new Date(now - 10_000).toISOString(),
      activityValidUntil: new Date(now + 60_000).toISOString(),
    });
    liveFacts.host.state = "offline";
    renderSessionDetailPageAt("/timeline/session-codex", {
      session: makeSession({ session_state: liveFacts }),
    });
    // The composer's NOW line says "Activity uncertain" (SessionChat tests).
    expect(screen.queryByTestId("session-header-state")).not.toBeInTheDocument();
  });

  it("renders Claude HUD readouts, permission mode, away recap banner, live background work during active work, and session crons", async () => {
    const user = userEvent.setup();
    const liveFacts = makeSessionStateFacts({
      access: "live_control",
      activity: "executing",
      tool: "Bash",
      observedAt: "2026-03-22T22:04:20Z",
      activityValidUntil: "2026-03-22T22:20:00Z",
    });
    liveFacts.delegation = {
      state: "active",
      count: 2,
      kinds: { agent: 1, monitor: 1 },
      items: [
        {
          id: "agent-a1",
          kind: "agent",
          status: "waiting",
          agent_type: "general-purpose",
          description: "Waiting on terminal-truth",
          started_at: "2026-03-22T22:00:00Z",
          session_id: "sess-sub-1",
          native_progress: { status: "waiting", tokens: 194_200, last_intent: "Polling bench", step_label: "Polling bench" },
        },
        {
          id: "mon-1",
          kind: "monitor",
          status: "running",
          description: "Watch canary ring",
        },
      ],
    };

    const session = makeSession({
      provider: "claude",
      cwd: "/Users/example/git/zerg/control-plane",
      git_branch: "main",
      permission_mode: "bypassPermissions",
      worktree: { name: "claude-fidelity", branch: "claude-fidelity" },
      recap: { text: "Landed Step 2 projections.", at: "2026-03-22T22:04:00Z" },
      session_crons: [{ id: "cron-1", schedule: "*/15 * * * *", prompt: "Check ring health" }],
      pending_background_agent_count: 1,
      usage_latest: {
        model: "claude-opus-4-7",
        effort: "high",
        context_tokens: 130_000,
        context_window: 1_000_000,
        used_percent: 13,
        cost_usd: 53.89,
        cumulative_duration_ms: 28_860_000,
        label: "opus 4.7 · 126k in · 27 out",
      },
      session_state: liveFacts,
    });

    renderSessionDetailPageAt("/timeline/session-codex", { session });

    expect(screen.getByTestId("session-usage")).toHaveTextContent("13% of 1.0M");
    expect(screen.getByTestId("session-cost")).toHaveTextContent("$53.89");
    expect(screen.getByTestId("session-cumulative-duration")).toHaveTextContent("8h 1m");
    expect(screen.queryByTestId("session-git-context")).not.toBeInTheDocument();
    expect(screen.getByTestId("session-identity")).toHaveAttribute(
      "title",
      expect.stringContaining("control-plane wt:claude-fidelity"),
    );
    expect(screen.queryByTestId("session-permission-mode")).not.toBeInTheDocument();
    expect(screen.getByTestId("session-away-recap")).toHaveTextContent("Landed Step 2 projections.");
    expect(screen.getByTestId("session-background-work-toggle")).toHaveTextContent(
      "1 agent (1 waiting), 1 monitor",
    );
    await openInfoDrawer(user);
    expect(screen.getByTestId("session-crons")).toHaveTextContent("*/15 * * * *");
  });

  it("shows the reasoning effort beside the model, not in the token details", () => {
    const session = makeSession({
      provider: "claude",
      usage_latest: {
        model: "claude-opus-5-5",
        effort: "high",
        context_tokens: 60_000,
        context_window: 1_000_000,
        output_tokens: 10,
        label: "opus 5.5 · high · 60k/1.0M ctx",
      },
    });

    renderSessionDetailPageAt("/timeline/session-codex", { session });

    expect(screen.getByTestId("session-header-model")).toHaveTextContent("opus 5.5 · high");
    expect(screen.getByTestId("session-hud-usage-panel")).toHaveTextContent("60k/1.0M ctx");
    expect(screen.getByTestId("session-hud-usage-panel")).not.toHaveTextContent("high");
  });

  it("says passive work once, on its BACKGROUND line, and opens the command roster from it", () => {
    const originalMatchMedia = window.matchMedia;
    vi.stubGlobal(
      "matchMedia",
      vi.fn((query: string) => ({
        matches: query === "(min-width: 1280px)",
        media: query,
        onchange: null,
        addListener: vi.fn(),
        removeListener: vi.fn(),
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
        dispatchEvent: vi.fn(),
      })),
    );
    try {
      const now = Date.parse("2026-03-22T22:04:30Z");
      const delegatedFacts = makeSessionStateFacts({
        access: "live_control",
        activity: "quiescent",
        observedAt: new Date(now - 5_000).toISOString(),
        activityValidUntil: new Date(now + 60_000).toISOString(),
      });
      delegatedFacts.host.state = "online";
      delegatedFacts.presentation.primary = {
        key: "delegated_work",
        label: "Background · 2 commands",
        tone: "idle",
        observed_at: new Date(now - 5_000).toISOString(),
      };
      delegatedFacts.delegation = {
        state: "pending",
        count: 2,
        kinds: { shell: 2 },
        items: [
          {
            id: "sh-1",
            kind: "shell",
            status: "running",
            description: "Wait for the zero-gain control run to finish",
            started_at: new Date(now - 180_000).toISOString(),
          },
          {
            id: "sh-2",
            kind: "shell",
            status: "running",
            description: "Wait for the second teacher search to converge",
            started_at: new Date(now - 120_000).toISOString(),
          },
        ],
      };

      const session = makeSession({
        provider: "claude",
        project: "g55",
        cwd: "/Users/example/git/g55",
        git_branch: "main",
        permission_mode: "bypassPermissions",
        usage_latest: {
          label: "fable 5.2",
        },
        session_state: delegatedFacts,
      });

      renderSessionDetailPageAt("/timeline/session-codex", { session });

      expect(screen.queryByTestId("session-header-state")).not.toBeInTheDocument();
      expect(screen.queryByTestId("session-git-context")).not.toBeInTheDocument();
      expect(screen.getByTestId("session-identity")).toHaveAttribute("title", expect.stringContaining("git:(main)"));
      expect(screen.getByTestId("session-identity").textContent).not.toContain("git:");
      expect(screen.getByTestId("session-identity").textContent?.match(/fable 5\.2/g)).toHaveLength(1);

      const toggle = screen.getByTestId("session-background-work-toggle");
      expect(toggle).toHaveTextContent("2 commands running");
      fireEvent.click(toggle);

      const line = screen.getByTestId("session-background-work");
      const list = screen.getByTestId("session-background-work-list");
      expect(line).toContainElement(list);
      expect(screen.queryByTestId("session-live-inspector")).not.toBeInTheDocument();
    } finally {
      window.matchMedia = originalMatchMedia;
    }
  });

  it("wires selected_model, selected_effort, and usage_latest cleanly into header HUD and context pane", async () => {
    const user = userEvent.setup();
    const session = makeSession({
      provider: "antigravity",
      selected_model: "gemini-4-neon-high",
      selected_effort: null,
      usage_latest: {
        model: "gemini-4-hydrogen-xhigh",
        model_label: "gemini-4-hydrogen",
        effort: "xhigh",
        context_tokens: 120_000,
        output_tokens: 450,
        label: "gemini-4-hydrogen · xhigh · 120k ctx",
      },
    });

    renderSessionDetailPageAt("/timeline/session-codex", { session });

    // Header HUD shows observed usage cleanly.
    expect(screen.getByTestId("session-header-model")).toHaveTextContent("gemini-4-hydrogen · xhigh");
    // Context pane shows both observed Model and distinct configured Next turn model.
    await openInfoDrawer(user);
    expect(screen.getByText("gemini-4-hydrogen (gemini-4-hydrogen-xhigh)")).toBeInTheDocument();
    expect(screen.getByText("Next turn")).toBeInTheDocument();
    expect(screen.getByText("gemini-4-neon-high")).toBeInTheDocument();
  });
});
