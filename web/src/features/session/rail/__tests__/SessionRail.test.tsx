import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter, Route, Routes } from "react-router";
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import type { AgentSession, TimelineSessionsListResponse } from "@/shared/api/agents";
import { makeSessionStateFacts } from "@/shared/test/sessionState";
import {
  RAIL_WIDTH_MAX,
  RAIL_WIDTH_MIN,
  RAIL_WIDTH_STORAGE_KEY,
  SessionRailFrame,
  buildRailRows,
  clampRailWidth,
  isNewSessionHotkey,
  isSwitcherHotkey,
  newSessionHotkeyLabel,
  parseRailWidth,
  railHotkeyIndex,
  railHotkeyLabel,
  railStatusFlag,
} from "../SessionRail";
import { filterSwitcherRows, previewFromTranscript, trimPreviewMarkdown } from "../SessionSwitcher";
import type { TranscriptAnswer, TranscriptWindow } from "@/shared/transcript/window";
import { followAllowed } from "../sessionFollower";

const fetchAgentSessionsMock = vi.hoisted(() => vi.fn());
const fetchWorkspaceMock = vi.hoisted(() => vi.fn());
const fetchTranscriptMock = vi.hoisted(() => vi.fn());
const navigateMock = vi.hoisted(() => vi.fn());

vi.mock("react-router", async (importOriginal) => {
  const actual = await importOriginal<typeof import("react-router")>();
  return { ...actual, useNavigate: () => navigateMock };
});

vi.mock("@/shared/api/agents", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/shared/api/agents")>();
  return {
    ...actual,
    fetchAgentSessions: fetchAgentSessionsMock,
    fetchAgentSessionWorkspace: fetchWorkspaceMock,
    fetchSessionTranscript: fetchTranscriptMock,
  };
});

/** Transcript rows: who spoke, what, and with which tool. */
function rows(...said: [role: string, text: string, tool?: string][]) {
  return said.map(([role, content_text, tool_name = null], at) => ({
    hash: String(at).padStart(8, "0"),
    item: { kind: "event", event: { role, content_text, tool_name } },
  })) as unknown as TranscriptWindow["rows"] & TranscriptAnswer["rows"];
}

function answer(...said: Parameters<typeof rows>): TranscriptAnswer {
  return {
    session_id: "s", rows: rows(...said), start: null, has_older: false, total: said.length,
    abandoned_events: 0, transcript_revision: 1,
  };
}

function session(id: string, title: string): AgentSession {
  return {
    id,
    provider: "claude",
    project: "zerg",
    device_id: "cinder",
    summary_title: title,
    timeline_title: title,
    user_messages: 1,
    assistant_messages: 1,
    tool_calls: 0,
    session_state: makeSessionStateFacts({ access: "live_control", activity: "quiescent" }),
  } as unknown as AgentSession;
}

function list(ids: string[]): TimelineSessionsListResponse {
  return {
    sessions: ids.map((id) => ({
      thread_id: id,
      timeline_anchor_at: null,
      head: session(id, `Session ${id}`),
      continuation_count: 0,
      started_origin_label: null,
      head_origin_label: null,
    })),
    total: ids.length,
    has_real_sessions: true,
  };
}

function Page() {
  return <output data-testid="page" />;
}

function renderRail(activeId: string) {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter initialEntries={[`/timeline/${activeId}`]}>
        <Routes>
          <Route
            path="/timeline/:sessionId"
            element={
              <SessionRailFrame activeSessionId={activeId} returnTo="/timeline">
                <Page />
              </SessionRailFrame>
            }
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

describe("rail hotkeys", () => {
  const press = (code: string, mods: Partial<KeyboardEvent> = {}) => ({
    code,
    ctrlKey: false,
    altKey: false,
    metaKey: false,
    shiftKey: false,
    ...mods,
  });

  it("uses Control on a Mac, since the browser keeps Command-number", () => {
    expect(railHotkeyIndex(press("Digit2", { ctrlKey: true }), true)).toBe(1);
    expect(railHotkeyIndex(press("Digit2", { metaKey: true }), true)).toBeNull();
    expect(railHotkeyIndex(press("Digit2", { ctrlKey: true, shiftKey: true }), true)).toBeNull();
    expect(railHotkeyLabel(1, true)).toBe("⌃2");
  });

  it("uses Alt elsewhere and ignores non-digit keys", () => {
    expect(railHotkeyIndex(press("Digit9", { altKey: true }), false)).toBe(8);
    expect(railHotkeyIndex(press("Digit9", { ctrlKey: true }), false)).toBeNull();
    expect(railHotkeyIndex(press("Digit0", { altKey: true }), false)).toBeNull();
    expect(railHotkeyIndex(press("KeyA", { altKey: true }), false)).toBeNull();
    expect(railHotkeyLabel(0, false)).toBe("Alt+1");
  });
});

describe("new session hotkey", () => {
  const press = (mods: Partial<KeyboardEvent>, code = "KeyN") => ({
    code,
    ctrlKey: false,
    altKey: false,
    metaKey: false,
    shiftKey: false,
    ...mods,
  });

  it("is Control-N on a Mac, since the browser keeps Command-N, and Alt-N elsewhere", () => {
    expect(isNewSessionHotkey(press({ ctrlKey: true }), true)).toBe(true);
    expect(isNewSessionHotkey(press({ metaKey: true }), true)).toBe(false);
    expect(isNewSessionHotkey(press({ ctrlKey: true, shiftKey: true }), true)).toBe(false);
    expect(isNewSessionHotkey(press({ altKey: true }), false)).toBe(true);
    expect(isNewSessionHotkey(press({ ctrlKey: true }), false)).toBe(false);
    expect(isNewSessionHotkey(press({ ctrlKey: true }, "KeyM"), true)).toBe(false);
    expect(newSessionHotkeyLabel(true)).toBe("⌃N");
    expect(newSessionHotkeyLabel(false)).toBe("Alt+N");
  });
});

describe("rail status word", () => {
  it("labels questions, authentication, and failures distinctly", () => {
    expect(railStatusFlag({ lamp: "waiting", needsUser: true })).toBe("Needs you");
    expect(railStatusFlag({ lamp: "waiting", needsUser: false })).toBeNull();
    expect(railStatusFlag({ lamp: "waiting", statusKey: "needs_answer", needsUser: false })).toBeNull();
    expect(railStatusFlag({ lamp: "idle", statusKey: "provider_auth_required" })).toBe("Sign in");
    expect(railStatusFlag({ lamp: "idle", failed: true })).toBe("Failed");
    expect(railStatusFlag({ lamp: "failed", failed: true, needsUser: true })).toBe("Needs you");
    expect(railStatusFlag({ lamp: "failed" })).toBe("Failed");
    expect(railStatusFlag({ lamp: "idle", needsUser: false })).toBeNull();
    for (const lamp of ["working", "idle", "ended", "done", "unknown"] as const) {
      expect(railStatusFlag({ lamp })).toBeNull();
    }
  });
});

describe("rail prefetch gate", () => {
  it("stands down on Data Saver and 2G-class links", () => {
    expect(followAllowed({ connection: { saveData: true } } as unknown as Navigator)).toBe(false);
    expect(followAllowed({ connection: { effectiveType: "2g" } } as unknown as Navigator)).toBe(false);
    expect(followAllowed({ connection: { effectiveType: "4g" } } as unknown as Navigator)).toBe(true);
    expect(followAllowed({} as Navigator)).toBe(true);
  });
});

describe("SessionRailFrame", () => {
  const platform = Object.getOwnPropertyDescriptor(window.navigator, "platform");

  beforeEach(() => {
    Object.defineProperty(window.navigator, "platform", { value: "MacIntel", configurable: true });
    fetchAgentSessionsMock.mockResolvedValue(list(["a", "b", "c"]));
    fetchWorkspaceMock.mockResolvedValue({});
    fetchTranscriptMock.mockResolvedValue(answer());
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.clearAllMocks();
    if (platform) Object.defineProperty(window.navigator, "platform", platform);
    else delete (window.navigator as { platform?: string }).platform;
  });

  it("spends the row on the title: status in the name, machine only in the tooltip", async () => {
    const twins = list(["a", "b", "c"]);
    twins.sessions[1].head = { ...session("b", "Deploy the proxy"), device_id: "cinder" } as AgentSession;
    twins.sessions[2].head = { ...session("c", "Deploy the proxy"), device_id: "cube" } as AgentSession;
    fetchAgentSessionsMock.mockResolvedValue(twins);
    renderRail("a");
    const rows = await screen.findAllByTestId("session-rail-row");
    const byId = (id: string) => rows.find((row) => row.getAttribute("data-session-id") === id)!;

    // An idle session shows no status word; its name still says it.
    expect(byId("a").querySelector(".session-rail__flag")).toBeNull();
    expect(byId("a").getAttribute("aria-label")).toMatch(/^Session a, cinder, \S/);
    // Same-titled rows stay plain; the machine is in the tooltip, not the row.
    expect(byId("b")).not.toHaveTextContent("cinder");
    expect(byId("c")).not.toHaveTextContent("cube");
    expect(byId("c").getAttribute("title")).toContain("cube");
  });

  it("lists recent sessions, marks the open one, and switches on Control-number", async () => {
    renderRail("a");
    const rows = await screen.findAllByTestId("session-rail-row");
    expect(rows.map((row) => row.getAttribute("data-session-id"))).toEqual(["a", "b", "c"]);
    expect(rows[0]).toHaveAttribute("aria-current", "page");
    expect(rows[1]).toHaveAttribute("aria-keyshortcuts", "Control+2");
    expect(document.querySelector(".session-rail__turns")).toBeNull();

    fireEvent.keyDown(window, { code: "Digit3", ctrlKey: true });
    expect(navigateMock).toHaveBeenCalledWith("/timeline/c", { state: { from: "/timeline" } });

    // The open session's own key does nothing; past the list does nothing.
    navigateMock.mockClear();
    fireEvent.keyDown(window, { code: "Digit1", ctrlKey: true });
    fireEvent.keyDown(window, { code: "Digit7", ctrlKey: true });
    expect(navigateMock).not.toHaveBeenCalled();
    expect(screen.getByTestId("page")).toBeInTheDocument();
  });

  it("puts New session first and opens the composer pane on click and on Control-N", async () => {
    renderRail("a");
    const button = await screen.findByTestId("session-rail-new");
    expect(button).toHaveTextContent("New session");
    expect(button).toHaveAttribute("aria-keyshortcuts", "Control+N");
    fireEvent.click(button);
    expect(navigateMock).toHaveBeenCalledWith("/timeline/new", { state: { from: "/timeline" } });

    navigateMock.mockClear();
    fireEvent.keyDown(window, { code: "KeyN", ctrlKey: true });
    expect(navigateMock).toHaveBeenCalledWith("/timeline/new", { state: { from: "/timeline" } });

    // Never from a text field, where Control-N moves the caret.
    navigateMock.mockClear();
    const field = document.createElement("textarea");
    document.body.appendChild(field);
    fireEvent.keyDown(field, { code: "KeyN", ctrlKey: true });
    field.remove();
    expect(navigateMock).not.toHaveBeenCalled();
  });

  it("shows a fire for each listed row and a second line only while a session works or waits", async () => {
    const mixed = list(["a", "b", "c"]);
    mixed.sessions[1].head = {
      ...session("b", "Working one"),
      session_state: makeSessionStateFacts({ access: "live_control", activity: "executing" }),
    } as AgentSession;
    mixed.sessions[2].head = {
      ...session("c", "Asking one"),
      session_state: makeSessionStateFacts({ access: "live_control", activity: "quiescent", pendingInteraction: true }),
    } as AgentSession;
    fetchAgentSessionsMock.mockResolvedValue(mixed);
    renderRail("a");
    const rows = await screen.findAllByTestId("session-rail-row");
    const byId = (id: string) => rows.find((row) => row.getAttribute("data-session-id") === id)!;

    for (const row of rows) expect(row.querySelector(".hearth-lamp")).not.toBeNull();
    expect(byId("a").querySelector("[data-testid='session-rail-detail']")).toBeNull();
    expect(byId("b").querySelector("[data-testid='session-rail-detail']")?.textContent).toMatch(/^Using Shell/);
    expect(byId("c").querySelector("[data-testid='session-rail-detail']")).toHaveTextContent("Needs your answer");
    expect(byId("c").querySelector(".session-rail__flag")).toHaveTextContent("Needs you");
  });

  it("warms the other listed sessions in list order, never the open one", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    fetchAgentSessionsMock.mockResolvedValue(list(Array.from({ length: 12 }, (_, i) => `s${i}`)));
    renderRail("s0");
    await screen.findAllByTestId("session-rail-row");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_000);
    });
    const warmed = fetchWorkspaceMock.mock.calls.map(([id]) => id);
    expect(warmed).not.toContain("s0");
    expect(warmed).toEqual(Array.from({ length: 11 }, (_, i) => `s${i + 1}`));
    expect(fetchTranscriptMock.mock.calls.map(([id]) => id)).toEqual(warmed);
  });

  it("ignores key repeat, and Alt-digit typed into a field off a Mac", async () => {
    renderRail("a");
    await screen.findAllByTestId("session-rail-row");
    fireEvent.keyDown(window, { code: "Digit2", ctrlKey: true, repeat: true });
    expect(navigateMock).not.toHaveBeenCalled();

    Object.defineProperty(window.navigator, "platform", { value: "Linux x86_64", configurable: true });
    const view = renderRail("a");
    await screen.findAllByTestId("session-rail-row");
    const field = document.createElement("textarea");
    view.container.appendChild(field);
    fireEvent.keyDown(field, { code: "Digit2", altKey: true });
    expect(navigateMock).not.toHaveBeenCalled();
  });

  it("does not warm anything while the tab is hidden", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    Object.defineProperty(document, "hidden", { value: true, configurable: true });
    try {
      renderRail("a");
      await screen.findAllByTestId("session-rail-row");
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5_000);
      });
      expect(fetchWorkspaceMock).not.toHaveBeenCalled();
      expect(fetchTranscriptMock).not.toHaveBeenCalled();
    } finally {
      delete (document as { hidden?: boolean }).hidden;
    }
  });

  it("does not warm anything on Data Saver", async () => {
    Object.defineProperty(window.navigator, "connection", {
      value: { saveData: true },
      configurable: true,
    });
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      renderRail("a");
      await screen.findAllByTestId("session-rail-row");
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5_000);
      });
      expect(fetchWorkspaceMock).not.toHaveBeenCalled();
      expect(fetchTranscriptMock).not.toHaveBeenCalled();
    } finally {
      delete (window.navigator as { connection?: unknown }).connection;
    }
  });
});

describe("session switcher", () => {
  const platform = Object.getOwnPropertyDescriptor(window.navigator, "platform");

  beforeEach(() => {
    Object.defineProperty(window.navigator, "platform", { value: "MacIntel", configurable: true });
    fetchAgentSessionsMock.mockResolvedValue(list(["a", "b", "c"]));
    fetchWorkspaceMock.mockResolvedValue({});
    fetchTranscriptMock.mockResolvedValue(answer(["user", "Ship it?"], ["assistant", "Shipped in abc123."]));
  });

  afterEach(() => {
    vi.clearAllMocks();
    if (platform) Object.defineProperty(window.navigator, "platform", platform);
    else delete (window.navigator as { platform?: string }).platform;
  });

  it("takes Command-K on a Mac and Control-K elsewhere", () => {
    const key = (mods: Partial<KeyboardEvent>) => ({ key: "k", ctrlKey: false, altKey: false, metaKey: false, shiftKey: false, ...mods });
    expect(isSwitcherHotkey(key({ metaKey: true }), true)).toBe(true);
    expect(isSwitcherHotkey(key({ ctrlKey: true }), true)).toBe(false);
    expect(isSwitcherHotkey(key({ ctrlKey: true }), false)).toBe(true);
    expect(isSwitcherHotkey(key({ metaKey: true, shiftKey: true }), true)).toBe(false);
  });

  it("filters on every term across title, machine and provider", () => {
    const rows = [
      { title: "Fix the flaky reconnect test", host: "cinder", provider: "codex" },
      { title: "OMP hang", host: "cube", provider: "omp" },
    ];
    expect(filterSwitcherRows(rows, "cube hang")).toEqual([rows[1]]);
    expect(filterSwitcherRows(rows, "  ")).toEqual(rows);
    expect(filterSwitcherRows(rows, "codex cube")).toEqual([]);
  });

  it("previews the newest ask and reply, skipping tool rows", () => {
    const preview = (...said: Parameters<typeof rows>) => previewFromTranscript({ rows: rows(...said) } as TranscriptWindow);
    expect(preview(["user", "first ask"], ["assistant", "reply"], ["assistant", "tool chatter", "Bash"])).toEqual({
      ask: "first ask", reply: "reply", askIsNewer: false,
    });
    expect(previewFromTranscript(undefined)).toEqual({ ask: null, reply: null, askIsNewer: false });
    expect(preview(["assistant", "old reply"], ["user", "new ask"])).toEqual({ ask: "new ask", reply: "old reply", askIsNewer: true });
  });

  it("opens on Command-K, filters, previews and opens the match on Enter", async () => {
    renderRail("a");
    await screen.findAllByTestId("session-rail-row");
    fireEvent.keyDown(window, { key: "k", metaKey: true });
    const input = screen.getByLabelText("Filter sessions");
    fireEvent.change(input, { target: { value: "session b" } });
    expect(screen.getAllByTestId("session-switcher-row")).toHaveLength(1);
    expect(await screen.findByText("Shipped in abc123.")).toBeInTheDocument();
    // Jump keys belong to the switcher's owner page only while it is closed.
    fireEvent.keyDown(window, { code: "Digit3", ctrlKey: true });
    expect(navigateMock).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: "Enter" });
    expect(navigateMock).toHaveBeenCalledWith("/timeline/b", { state: { from: "/timeline" } });
    expect(screen.queryByTestId("session-switcher")).not.toBeInTheDocument();
  });

  it("searches full history on the server when a session is outside the rail", async () => {
    const olderCard = {
      thread_id: "older-clk",
      timeline_anchor_at: "2026-12-05T01:02:28Z",
      head: {
        ...session("older-clk", "CLK350 Thermostat, Cluster LCD, Convertible Top…"),
        match_snippet: "ordered the thermostat for the clk350",
      },
      continuation_count: 1,
      started_origin_label: null,
      head_origin_label: null,
    };
    fetchAgentSessionsMock.mockImplementation((filters?: { query?: string }) => {
      if (filters?.query === "clk350") {
        return Promise.resolve({ sessions: [olderCard], total: 1 });
      }
      return Promise.resolve(list(["a", "b", "c"]));
    });

    renderRail("a");
    await screen.findAllByTestId("session-rail-row");
    fireEvent.keyDown(window, { key: "k", metaKey: true });
    const input = screen.getByLabelText("Filter sessions");
    fireEvent.change(input, { target: { value: "clk350" } });

    expect(screen.getByText("Searching all sessions…")).toBeInTheDocument();
    const rows = await screen.findAllByTestId("session-switcher-row");
    expect(rows).toHaveLength(1);
    expect(rows[0]).toHaveTextContent("CLK350 Thermostat, Cluster LCD, Convertible Top…");
    expect(rows[0]).toHaveAttribute("data-source", "archive");
    expect(fetchAgentSessionsMock).toHaveBeenCalledWith(
      { query: "clk350", limit: 20, sort: "relevance" },
      expect.anything(),
    );
    expect(screen.getByTestId("session-switcher-match")).toHaveTextContent("ordered the thermostat for the clk350");

    fireEvent.keyDown(input, { key: "Enter" });
    expect(navigateMock).toHaveBeenCalledWith("/timeline/older-clk", { state: { from: "/timeline" } });
  });

  it("deduplicates rail hits against server search results and labels older hits", async () => {
    const olderCard = {
      thread_id: "older-b",
      timeline_anchor_at: "2026-12-02T22:00:00Z",
      head: session("older-b", "Older session b"),
      continuation_count: 1,
      started_origin_label: null,
      head_origin_label: null,
    };
    fetchAgentSessionsMock.mockImplementation((filters?: { query?: string }) => {
      if (filters?.query === "session b") {
        return Promise.resolve({
          sessions: [...list(["b"]).sessions, olderCard],
          total: 2,
        });
      }
      return Promise.resolve(list(["a", "b", "c"]));
    });

    renderRail("a");
    await screen.findAllByTestId("session-rail-row");
    fireEvent.keyDown(window, { key: "k", metaKey: true });
    const input = screen.getByLabelText("Filter sessions");
    fireEvent.change(input, { target: { value: "session b" } });

    await screen.findByText("All sessions");
    const rows = screen.getAllByTestId("session-switcher-row");
    expect(rows.map((el) => el.id)).toEqual(["session-switcher-b", "session-switcher-older-b"]);
  });
});

describe("session switcher preview fetching", () => {
  const platform = Object.getOwnPropertyDescriptor(window.navigator, "platform");

  beforeEach(() => {
    Object.defineProperty(window.navigator, "platform", { value: "MacIntel", configurable: true });
    fetchAgentSessionsMock.mockResolvedValue(list(["a", "b", "c", "d"]));
    fetchTranscriptMock.mockResolvedValue(answer());
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.clearAllMocks();
    if (platform) Object.defineProperty(window.navigator, "platform", platform);
    else delete (window.navigator as { platform?: string }).platform;
  });

  it("fetches only the row the highlight rests on, not every row it passes", async () => {
    // Data Saver turns background following off, so every read here is the switcher's.
    Object.defineProperty(window.navigator, "connection", { value: { saveData: true }, configurable: true });
    onTestFinished(() => {
      delete (window.navigator as { connection?: unknown }).connection;
    });
    renderRail("a");
    await screen.findAllByTestId("session-rail-row");
    vi.useFakeTimers({ shouldAdvanceTime: false });
    fireEvent.keyDown(window, { key: "k", metaKey: true });
    const input = screen.getByLabelText("Filter sessions");
    fireEvent.keyDown(input, { key: "ArrowDown" });
    fireEvent.keyDown(input, { key: "ArrowDown" });
    fireEvent.keyDown(input, { key: "ArrowDown" });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(300);
    });
    const previewed = fetchTranscriptMock.mock.calls.map(([id]) => id);
    // The first row previews on open (normally the open, already cached
    // session); rows the arrows only passed over are never fetched.
    expect(previewed).toContain("d");
    expect(previewed).not.toContain("b");
    expect(previewed).not.toContain("c");
  });

  it("asks again for a session it already holds, which may be from last week", async () => {
    Object.defineProperty(window.navigator, "connection", { value: { saveData: true }, configurable: true });
    onTestFinished(() => {
      delete (window.navigator as { connection?: unknown }).connection;
    });
    fetchTranscriptMock.mockResolvedValue(answer(["user", "old ask"]));
    renderRail("a");
    await screen.findAllByTestId("session-rail-row");
    const rest = async () => {
      fireEvent.keyDown(window, { key: "k", metaKey: true });
      await act(() => new Promise((resolve) => setTimeout(resolve, 400)));
    };
    await rest();
    expect(await screen.findByText("old ask")).toBeInTheDocument();
    fireEvent.keyDown(screen.getByLabelText("Filter sessions"), { key: "Escape" });
    fetchTranscriptMock.mockResolvedValue(answer(["user", "new ask"]));
    await rest();
    expect(await screen.findByText("new ask")).toBeInTheDocument();
  });
});

describe("session switcher focus", () => {
  const platform = Object.getOwnPropertyDescriptor(window.navigator, "platform");

  beforeEach(() => {
    Object.defineProperty(window.navigator, "platform", { value: "MacIntel", configurable: true });
    fetchAgentSessionsMock.mockResolvedValue(list(["a", "b"]));
    fetchTranscriptMock.mockResolvedValue(answer());
  });

  afterEach(() => {
    vi.clearAllMocks();
    if (platform) Object.defineProperty(window.navigator, "platform", platform);
    else delete (window.navigator as { platform?: string }).platform;
  });

  it("returns focus to where it was when the switcher closes", async () => {
    const view = renderRail("a");
    await screen.findAllByTestId("session-rail-row");
    const composer = document.createElement("textarea");
    view.container.appendChild(composer);
    composer.focus();

    fireEvent.keyDown(window, { key: "k", metaKey: true });
    const field = screen.getByLabelText("Filter sessions");
    expect(field).toHaveFocus();
    fireEvent.keyDown(field, { key: "Escape" });
    await act(async () => {
      await Promise.resolve();
    });
    expect(screen.queryByTestId("session-switcher")).not.toBeInTheDocument();
    expect(composer).toHaveFocus();
  });
});

describe("trimPreviewMarkdown", () => {
  it("cuts at a block boundary, never mid-heading or mid-list", () => {
    const text = `## Where things stand\n\nFirst paragraph.\n\n- **Task generator:** ${"x".repeat(80)}`;
    expect(trimPreviewMarkdown(text, 60)).toBe("## Where things stand\n\nFirst paragraph.…");
    expect(trimPreviewMarkdown("short", 60)).toBe("short");
    expect(trimPreviewMarkdown("y".repeat(100), 60)).toBe(`${"y".repeat(60)}…`);
  });

  it("never leaves a code fence open", () => {
    const fence = "`".repeat(3);
    const text = `Intro line here.\n\n${fence}sh\necho one\n\necho two\n${"z".repeat(80)}\n${fence}`;
    expect(trimPreviewMarkdown(text, 50)).toBe("Intro line here.…");
    // An inline triple-backtick after the opener does not fool the cut.
    const inline = `Intro line here.\n\n${fence}sh\nrun ${fence}x${fence} now\n\necho two\n${"z".repeat(80)}`;
    expect(trimPreviewMarkdown(inline, 60)).toBe("Intro line here.…");
    // Indented and tilde fences count too.
    const tilde = `Intro line here.\n\n  ~~~\necho one\n\necho two\n${"z".repeat(80)}`;
    expect(trimPreviewMarkdown(tilde, 50)).toBe("Intro line here.…");
    // A fence on the first line is closed, not cut to nothing.
    const first = `${fence}sh\necho one\n\necho two\n${"z".repeat(80)}`;
    expect(trimPreviewMarkdown(first, 40)).toBe(`${fence}sh\necho one\n…\n${fence}`);
  });
});

describe("rail rows follow the Timeline's tiers", () => {
  function card(id: string, head: Partial<AgentSession>, state: Parameters<typeof makeSessionStateFacts>[0]) {
    return {
      thread_id: id,
      timeline_anchor_at: null,
      head: { ...session(id, `Session ${id}`), ...head, session_state: makeSessionStateFacts(state) },
      continuation_count: 0,
      started_origin_label: null,
      head_origin_label: null,
    } as unknown as TimelineSessionsListResponse["sessions"][number];
  }

  it("puts open sessions (working and unread Console) first, then history, and leaves automation runs on the Timeline", () => {
    const rows = buildRailRows(
      [
        card("idle", { started_at: "2026-10-06T10:00:00Z" }, { activity: "quiescent", access: "live_control" }),
        card("canary", { launch_actor: "automation", started_at: "2026-10-06T12:00:00Z" }, { activity: "quiescent" }),
        card("working", { started_at: "2026-10-06T09:00:00Z" }, { activity: "thinking", access: "live_control" }),
        card("result", { started_at: "2026-10-06T11:00:00Z" }, { mode: "console", activity: "quiescent", unread: true, lastResultAt: "2026-10-06T11:00:00Z" }),
      ],
      Date.parse("2026-10-06T12:30:00Z"),
      null,
    );
    expect(rows.map((row) => [row.id, row.group])).toEqual([
      ["result", "open"],
      ["working", "open"],
      ["idle", "history"],
    ]);
    expect(rows[0].unread).toBe(true);
    expect(rows[0].canDone).toBe(true);
    expect(rows[1].lamp).toBe("working");
  });

  it("files an open session the list does not carry yet by its own tier, not under History", () => {
    // A new OMP session has no saved rows until its first turn ends, so the list does not carry it.
    const cards = [
      card("working", {}, { activity: "thinking", access: "live_control" }),
      card("idle", {}, { activity: "quiescent", access: "live_control" }),
    ];
    const active = { id: "new", title: "New", provider: "omp", host: null, stateText: "Running a command", tone: "live" as const };
    const tiers = (open: boolean) =>
      buildRailRows(cards, Date.now(), { ...active, open }).map((row) => [row.id, row.group]);
    expect(tiers(true)).toEqual([
      ["new", "open"],
      ["working", "open"],
      ["idle", "history"],
    ]);
    expect(tiers(false)).toEqual([
      ["working", "open"],
      ["new", "history"],
      ["idle", "history"],
    ]);
  });

  it("lists automation runs only when asked, for the switcher", () => {
    const cards = [
      card("a", {}, { activity: "quiescent" }),
      card("canary", { launch_actor: "automation" }, { activity: "quiescent" }),
    ];
    expect(buildRailRows(cards, Date.now(), null).map((row) => row.id)).toEqual(["a"]);
    expect(buildRailRows(cards, Date.now(), null, { includeAutomation: true }).map((row) => row.id).sort()).toEqual([
      "a",
      "canary",
    ]);
  });

  it("keeps the open session listed with its own words even when the Timeline hides it", () => {
    const rows = buildRailRows(
      [card("a", {}, { activity: "quiescent" })],
      Date.now(),
      { id: "auto", title: "Run echo hello in bash", provider: "omp", host: "cinder", stateText: "Idle", tone: "cool" },
    );
    expect(rows.map((row) => row.id)).toEqual(["auto", "a"]);
    expect(rows[0]).toMatchObject({ stateText: "Idle", lamp: "idle", group: "history" });
  });

  it("keeps failed and unread outcomes distinct from answer requests", () => {
    const question = card("question", {}, { activity: "quiescent", pendingInteraction: true });
    const failed = card("failed", {}, { activity: "unknown", pendingInteraction: true });
    failed.head.session_state.pending_interaction!.can_respond = false;
    failed.head.session_state.run = { lifecycle: "ended", end_reason: "run_failed" };
    failed.head.session_state.presentation.primary = {
      key: "ended",
      label: "Run failed",
      tone: "blocked",
      observed_at: "2026-10-06T11:00:00Z",
    };
    const answerableEnded = card("answerable-ended", {}, { activity: "unknown", pendingInteraction: true });
    answerableEnded.head.session_state.run = { lifecycle: "ended", end_reason: "run_failed" };
    answerableEnded.head.session_state.presentation.primary = {
      key: "needs_answer",
      label: "Needs answer",
      tone: "blocked",
      observed_at: "2026-10-06T11:00:00Z",
    };
    const unanswerableUnknown = card("unanswerable-unknown", {}, { activity: "unknown", pendingInteraction: true });
    unanswerableUnknown.head.session_state.pending_interaction!.can_respond = false;
    unanswerableUnknown.head.session_state.run = { lifecycle: "unknown" };
    unanswerableUnknown.head.session_state.presentation.primary = {
      key: "activity_unknown",
      label: "Activity unknown",
      tone: "quiet",
      observed_at: "2026-10-06T11:00:00Z",
    };
    const unreadFailed = card(
      "unread-failed",
      {},
      { activity: "unknown", mode: "console", unread: true, lastResultAt: "2026-10-06T11:00:00Z" },
    );
    unreadFailed.head.session_state.run = { lifecycle: "ended", end_reason: "run_failed" };
    unreadFailed.head.session_state.presentation.primary = {
      key: "ended",
      label: "Run failed",
      tone: "blocked",
      observed_at: "2026-10-06T11:00:00Z",
    };
    const stalled = card("stalled", {}, { activity: "stalled" });

    const rows = buildRailRows(
      [question, failed, answerableEnded, unanswerableUnknown, unreadFailed, stalled],
      Date.parse("2026-10-06T12:30:00Z"),
      null,
    );
    const byId = new Map(rows.map((row) => [row.id, row]));

    expect(railStatusFlag(byId.get("question")!)).toBe("Needs you");
    expect(railStatusFlag(byId.get("failed")!)).toBe("Failed");
    expect(byId.get("failed")!.stateText).toBe("Run failed");
    expect(railStatusFlag(byId.get("answerable-ended")!)).toBe("Needs you");
    expect(railStatusFlag(byId.get("unanswerable-unknown")!)).toBeNull();
    expect(railStatusFlag(byId.get("unread-failed")!)).toBe("Failed");
    expect(railStatusFlag(byId.get("stalled")!)).toBeNull();
  });

  it("names what the provider failed on instead of a bare Run failed", () => {
    const outOfCredits = card("credits", {}, { activity: "quiescent", mode: "console" });
    outOfCredits.head.session_state.run = { lifecycle: "ended", end_reason: "provider_quota_exceeded" };
    outOfCredits.head.session_state.presentation.primary = {
      key: "provider_error",
      label: "Usage limit reached",
      tone: "blocked",
      observed_at: "2026-10-06T11:00:00Z",
    };

    const [row] = buildRailRows([outOfCredits], Date.parse("2026-10-06T12:30:00Z"), null);

    expect(railStatusFlag(row)).toBe("Failed");
    expect(row.stateText).not.toBe("Run failed");
  });
  it("reads a listed session from its card whether or not it is open", () => {
    // The flame used to follow selection: the open row took the page's words
    // while every other row showed the list's copy.
    const now = Date.parse("2026-10-06T12:30:00Z");
    const working = card("working", {}, { activity: "thinking", access: "live_control" });
    const closed = buildRailRows([working], now, null)[0];
    const opened = buildRailRows([working], now, {
      id: "working",
      title: "Stale page words",
      provider: "claude",
      host: "cinder",
      stateText: "Idle",
      tone: "cool",
      statusKey: "idle",
    })[0];

    expect(opened).toEqual(closed);
    expect(opened.group).toBe("open");
  });

  it("preserves explicit status when the active page replaces its list row", () => {
    const failed = buildRailRows([], Date.parse("2026-10-06T12:30:00Z"), {
      id: "failed",
      title: "Earlier run failed",
      provider: "codex",
      host: "cinder",
      stateText: "Run failed",
      tone: "attention",
      statusKey: "ended",
      failed: true,
      needsUser: false,
    })[0];
    const question = buildRailRows([], Date.parse("2026-10-06T12:30:00Z"), {
      id: "question",
      title: "Image model eval plan",
      provider: "codex",
      host: "cinder",
      stateText: "Needs answer",
      tone: "attention",
      statusKey: "needs_answer",
      needsUser: true,
    })[0];

    expect(railStatusFlag(failed)).toBe("Failed");
    expect(railStatusFlag(question)).toBe("Needs you");
  });

  it("keeps cool tone while preserving delegated work detail for passive background waits", () => {
    const now = Date.parse("2026-10-06T12:30:00Z");
    const passiveCard = card("passive-bg", { working_set: "open" }, { activity: "idle" });
    passiveCard.head.session_state.delegation = {
      state: "pending",
      count: 1,
      kinds: { shell: 1 },
      observed_at: "2026-10-06T12:29:00Z",
      valid_until: "2026-10-06T12:40:00Z",
      items: [{ id: "sh-1", kind: "shell", status: "running", description: "Tail QA" }],
    };
    passiveCard.head.session_state.presentation.primary = {
      key: "delegated_work",
      label: "Background · 1 command",
      tone: "idle",
      observed_at: "2026-10-06T12:29:00Z",
    };
    passiveCard.head.session_state.presentation.signal = {
      state: "quiet",
      valid_until: "2026-10-06T12:40:00Z",
    };

    const rows = buildRailRows([passiveCard], now, {
      id: "passive-bg",
      title: "Passive bg",
      provider: "claude",
      host: "cinder",
      stateText: "Background · 1 command",
      tone: "cool",
      statusKey: "delegated_work",
    });
    expect(rows[0].tone).toBe("cool");
    expect(rows[0].detail).toBe("Background · 1 command");
    expect(rows[0].hearth?.mode).toBe("background");

    const listedOnly = buildRailRows([passiveCard], now, null);
    expect(listedOnly[0].tone).toBe("cool");
    expect(listedOnly[0].detail).toBe("Background · 1 command");
    expect(listedOnly[0].hearth?.mode).toBe("background");

    const expired = buildRailRows([passiveCard], Date.parse("2026-10-06T12:41:00Z"), null);
    expect(expired[0].hearth?.mode).toBe("idle");
  });
});

describe("rail resizing", () => {
  beforeEach(() => {
    window.localStorage.clear();
    vi.stubGlobal("PointerEvent", MouseEvent);
    fetchAgentSessionsMock.mockResolvedValue(list(["a", "b"]));
    fetchWorkspaceMock.mockResolvedValue({ session: session("a", "Session a"), timeline: { events: [] } });
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    window.localStorage.clear();
  });

  it("parses and clamps rail width bounds", () => {
    expect(parseRailWidth(null)).toBeNull();
    expect(parseRailWidth("300")).toBeNull();
    expect(parseRailWidth(Number.NaN)).toBeNull();
    expect(parseRailWidth(120)).toBe(RAIL_WIDTH_MIN);
    expect(parseRailWidth(900)).toBe(RAIL_WIDTH_MAX);
    expect(parseRailWidth(342.4)).toBe(342);

    expect(clampRailWidth(100, 1440)).toBe(RAIL_WIDTH_MIN);
    expect(clampRailWidth(800, 1440)).toBe(RAIL_WIDTH_MAX);
    expect(clampRailWidth(520, 800)).toBe(380);
  });

  it("drags the separator to resize, persists width, and double-clicks to reset", async () => {
    const { container } = renderRail("a");
    await screen.findAllByTestId("session-rail-row");

    const frame = container.querySelector<HTMLElement>(".session-rail-frame")!;
    const resizer = screen.getByTestId("session-rail-resizer");

    expect(resizer).toHaveAttribute("role", "separator");
    expect(resizer).toHaveAttribute("aria-orientation", "vertical");

    fireEvent.pointerDown(resizer, { pointerId: 1, button: 0, clientX: 288 });
    expect(frame).toHaveAttribute("data-resizing", "true");

    fireEvent.pointerMove(resizer, { pointerId: 1, clientX: 368 });
    fireEvent.pointerUp(resizer, { pointerId: 1, clientX: 368 });

    expect(frame).not.toHaveAttribute("data-resizing");
    expect(frame.style.getPropertyValue("--session-rail-width")).toBe("368px");
    expect(resizer).toHaveAttribute("aria-valuenow", "368");
    expect(window.localStorage.getItem(RAIL_WIDTH_STORAGE_KEY)).toBe("368");

    fireEvent.doubleClick(resizer);
    expect(frame.style.getPropertyValue("--session-rail-width")).toBe("");
    expect(window.localStorage.getItem(RAIL_WIDTH_STORAGE_KEY)).toBe("null");
  });

  it("supports keyboard resizing on the separator", async () => {
    const { container } = renderRail("a");
    await screen.findAllByTestId("session-rail-row");

    const frame = container.querySelector<HTMLElement>(".session-rail-frame")!;
    const resizer = screen.getByTestId("session-rail-resizer");

    fireEvent.keyDown(resizer, { key: "ArrowRight" });
    expect(frame.style.getPropertyValue("--session-rail-width")).toBe("304px");

    fireEvent.keyDown(resizer, { key: "ArrowLeft", shiftKey: true });
    expect(frame.style.getPropertyValue("--session-rail-width")).toBe("256px");

    fireEvent.keyDown(resizer, { key: "Home" });
    expect(frame.style.getPropertyValue("--session-rail-width")).toBe(`${RAIL_WIDTH_MIN}px`);

    fireEvent.keyDown(resizer, { key: "End" });
    expect(frame.style.getPropertyValue("--session-rail-width")).toBe(`${RAIL_WIDTH_MAX}px`);
  });
});


describe("rail live list", () => {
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

  beforeEach(() => {
    MockEventSource.instances = [];
    vi.stubGlobal("EventSource", MockEventSource as unknown as typeof EventSource);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("moves a session out of Open when the stream says its run ended, without a poll", async () => {
    const live = list(["a", "b"]);
    live.sessions[0].head.session_state = makeSessionStateFacts({ access: "live_control", activity: "thinking" });
    fetchAgentSessionsMock.mockReset();
    fetchAgentSessionsMock.mockResolvedValue(live);
    fetchWorkspaceMock.mockResolvedValue({ session: session("b", "Session b"), timeline: { events: [] } });

    renderRail("b");
    const stream = MockEventSource.instances.find((source) => source.url.includes("/timeline/sessions/stream"));
    expect(stream?.url).toContain("snapshot=true");
    act(() => stream!.emit("timeline_snapshot", live));
    expect(await screen.findByText("Open")).toBeTruthy();
    const ended = { ...live.sessions[0], head: { ...live.sessions[0].head } };
    ended.head.session_state = makeSessionStateFacts({ access: "live_control", activity: "quiescent" });
    act(() => {
      stream!.emit("session_upsert", { session: ended });
    });

    await waitFor(() => expect(screen.queryByText("Open")).toBeNull());
    expect(fetchAgentSessionsMock).not.toHaveBeenCalled();
  });
});
