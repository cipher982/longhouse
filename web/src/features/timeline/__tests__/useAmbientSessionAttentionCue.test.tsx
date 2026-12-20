import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter, Route, Routes } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AmbientSessionAttentionCue } from "../useAmbientSessionAttentionCue";
import { SessionRailFrame } from "@/features/session/rail/SessionRail";
import type { AgentSession, TimelineSessionCard, TimelineSessionsListResponse } from "@/shared/api/agents";
import { makeSessionStateFacts } from "@/shared/test/sessionState";

const fetchAgentSessionsMock = vi.hoisted(() => vi.fn());
const fetchWorkspaceMock = vi.hoisted(() => vi.fn());

vi.mock("@/shared/api/agents", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/shared/api/agents")>();
  return {
    ...actual,
    fetchAgentSessions: fetchAgentSessionsMock,
    fetchAgentSessionWorkspace: fetchWorkspaceMock,
  };
});

class MockEventSource {
  static instances: MockEventSource[] = [];
  static readonly CLOSED = 2;
  readyState = 1;
  url: string;
  listeners = new Map<string, EventListener[]>();
  close = vi.fn();

  constructor(url: string) {
    this.url = url;
    MockEventSource.instances.push(this);
  }

  addEventListener(type: string, listener: EventListener) {
    this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener]);
  }

  emit(type: string, payload: unknown) {
    for (const listener of this.listeners.get(type) ?? []) {
      listener({ data: JSON.stringify(payload) } as MessageEvent);
    }
  }
}

function setDocumentHidden(hidden: boolean) {
  Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
}

function card(
  id: string,
  needsAttention: boolean,
  options: { closed?: boolean; launchState?: "failed" | "abandoned" } = {},
): TimelineSessionCard {
  return {
    thread_id: id,
    timeline_anchor_at: null,
    continuation_count: 0,
    started_origin_label: null,
    head_origin_label: null,
    head: {
      id,
      provider: "claude",
      project: "zerg",
      summary_title: `Session ${id}`,
      timeline_title: `Session ${id}`,
      user_messages: 1,
      assistant_messages: 1,
      tool_calls: 0,
      session_state: makeSessionStateFacts({
        pendingInteraction: needsAttention,
        closed: options.closed,
        launchState: options.launchState,
      }),
    } as unknown as AgentSession,
  } as TimelineSessionCard;
}

function list(cards: TimelineSessionCard[]): TimelineSessionsListResponse {
  return { sessions: cards, total: cards.length, has_real_sessions: true };
}

function renderSessionPage(queryClient: QueryClient, activeId: string) {
  return render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter initialEntries={[`/timeline/${activeId}`]}>
        <AmbientSessionAttentionCue />
        <Routes>
          <Route
            path="/timeline/:sessionId"
            element={
              <SessionRailFrame activeSessionId={activeId} returnTo="/timeline">
                <output data-testid="page" />
              </SessionRailFrame>
            }
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

describe("AmbientSessionAttentionCue", () => {
  const setAppBadge = vi.fn(() => Promise.resolve());
  const clearAppBadge = vi.fn(() => Promise.resolve());

  beforeEach(() => {
    const title = document.querySelector("title") ?? document.head.appendChild(document.createElement("title"));
    title.textContent = "Session b · Longhouse";
    document.head.querySelectorAll('link[rel="icon"]').forEach((link) => link.remove());
    const icon = document.createElement("link");
    icon.rel = "icon";
    icon.href = "/favicon-32.png?v=build123";
    document.head.appendChild(icon);
    setAppBadge.mockClear();
    clearAppBadge.mockClear();
    Object.defineProperty(navigator, "setAppBadge", { configurable: true, value: setAppBadge });
    Object.defineProperty(navigator, "clearAppBadge", { configurable: true, value: clearAppBadge });
    MockEventSource.instances = [];
    vi.stubGlobal("EventSource", MockEventSource as unknown as typeof EventSource);
    fetchAgentSessionsMock.mockReset();
    fetchWorkspaceMock.mockReset();
    fetchWorkspaceMock.mockResolvedValue({ session: card("b", false).head, timeline: { events: [] } });
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    delete (document as { hidden?: boolean }).hidden;
  });

  it("counts from the rail's list while hidden, updated by a stream message", async () => {
    setDocumentHidden(true);
    const initial = list([card("a", false), card("b", false)]);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    renderSessionPage(queryClient, "b");
    act(() => MockEventSource.instances.find((source) => source.url.includes("/timeline/sessions/stream"))!.emit("timeline_snapshot", initial));
    await screen.findAllByTestId("session-rail-row");

    // The rail keeps its stream while hidden; nothing needs the user yet.
    const stream = MockEventSource.instances.find((source) => source.url.includes("/timeline/sessions/stream"));
    expect(stream).toBeTruthy();
    expect(document.title).toBe("Session b · Longhouse");

    act(() => {
      stream!.emit("session_upsert", { session: card("a", true) });
    });
    await waitFor(() => {
      expect(document.title).toBe("● Blocked · Longhouse");
      expect(setAppBadge).toHaveBeenLastCalledWith(1);
      expect(document.querySelector('link[rel="icon"]')?.getAttribute("href")).toContain("favicon-32.png?v=build123&attention=1");
    });

    act(() => {
      stream!.emit("session_upsert", { session: card("b", true) });
    });
    await waitFor(() => {
      expect(document.title).toBe("● 2 blocked · Longhouse");
      expect(setAppBadge).toHaveBeenLastCalledWith(2);
    });

    // A closed session and a failed launch no longer need the user.
    act(() => {
      stream!.emit("session_upsert", { session: card("a", true, { closed: true }) });
      stream!.emit("session_upsert", { session: card("b", true, { launchState: "failed" }) });
    });
    await waitFor(() => {
      expect(document.title).toBe("Session b · Longhouse");
      expect(clearAppBadge).toHaveBeenCalled();
      expect(document.querySelector('link[rel="icon"]')?.getAttribute("href")).toMatch(/favicon-32\.png\?v=build123$/);
    });
    expect(fetchAgentSessionsMock).not.toHaveBeenCalled();
  });

  it("clears on return and gives the page its own title back", async () => {
    setDocumentHidden(true);
    const initial = list([card("a", true), card("b", false)]);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    renderSessionPage(queryClient, "b");
    act(() => MockEventSource.instances.find((source) => source.url.includes("/timeline/sessions/stream"))!.emit("timeline_snapshot", initial));
    await waitFor(() => expect(document.title).toBe("● Blocked · Longhouse"));

    act(() => {
      setDocumentHidden(false);
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await waitFor(() => {
      expect(document.title).toBe("Session b · Longhouse");
      expect(clearAppBadge).toHaveBeenCalled();
    });
  });

  it("ignores a list no page is showing", async () => {
    setDocumentHidden(true);
    const queryClient = new QueryClient();
    queryClient.setQueryData(["agent-sessions", { limit: 50 }], list([card("a", true)]));

    render(
      <QueryClientProvider client={queryClient}>
        <AmbientSessionAttentionCue />
      </QueryClientProvider>,
    );

    await act(async () => {});
    expect(document.title).toBe("Session b · Longhouse");
    expect(setAppBadge).not.toHaveBeenCalled();
  });
});
