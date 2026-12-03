import { describe, expect, it } from "vitest";
import { fireEvent, render, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import {
  BackgroundTaskFrontier,
  BackgroundTaskRoster,
  summarizeBackgroundRoster,
} from "../BackgroundTaskRoster";
import type { SessionStateFacts } from "@/shared/api/agents";

describe("BackgroundTaskRoster", () => {
  it("renders nothing when there are no active delegation items or pending background agents", () => {
    const { container } = render(
      <MemoryRouter>
        <BackgroundTaskRoster delegation={null} pendingBackgroundAgentCount={0} nowMs={Date.now()} />
      </MemoryRouter>,
    );
    expect(container.firstChild).toBeNull();
  });

  it("separates running/waiting agents, shells, and monitors and expands nested subagents with clickable child links", () => {
    const nowMs = Date.parse("2026-04-15T16:12:00Z");
    const delegation: SessionStateFacts["delegation"] = {
      state: "pending",
      count: 4,
      items: [
        {
          id: "agent-root",
          kind: "agent",
          status: "waiting",
          agent_type: "general-purpose",
          description: "Waiting on bench terminal output",
          started_at: "2026-04-15T16:10:00Z",
          session_id: "sess-child-1",
          native_progress: {
            status: "waiting",
            last_intent: "Waiting for gate result",
            step_label: "Waiting for gate result",
            tokens: 194_200,
          },
        },
        {
          id: "agent-nested",
          kind: "agent",
          status: "running",
          agent_type: "Explore",
          is_fork: true,
          parent_agent_id: "root",
          spawn_depth: 2,
          description: "Inspect parser subagents loader",
          started_at: "2026-04-15T16:11:00Z",
          session_id: "sess-child-2",
          native_progress: {
            status: "running",
            current_tool: "Grep",
            step_label: "Searching",
            tokens: 42_500,
            tool_count: 5,
          },
        },
        {
          id: "shell-1",
          kind: "shell",
          status: "running",
          description: "Run cargo test",
          started_at: "2026-04-15T16:11:30Z",
        },
        {
          id: "mon-1",
          kind: "monitor",
          status: "running",
          description: "Watch canary promotion",
          started_at: "2026-04-15T16:11:00Z",
        },
      ],
    };

    expect(summarizeBackgroundRoster(delegation.items!, 2)).toBe(
      "2 agents (1 running, 1 waiting) · 1 shell · 1 monitor",
    );

    render(
      <MemoryRouter>
        <BackgroundTaskRoster delegation={delegation} pendingBackgroundAgentCount={2} nowMs={nowMs} />
      </MemoryRouter>,
    );

    const toggle = screen.getByTestId("session-background-roster-toggle");
    expect(toggle).toHaveTextContent("2 agents (1 running, 1 waiting) · 1 shell · 1 monitor");
    expect(screen.queryByTestId("session-background-roster-list")).not.toBeInTheDocument();

    fireEvent.click(toggle);
    const list = screen.getByTestId("session-background-roster-list");
    const rows = within(list).getAllByTestId("session-background-roster-item");
    expect(rows).toHaveLength(4);
    expect(rows[0]).toHaveAttribute("data-task-status", "waiting");
    expect(rows[0]).toHaveAttribute("data-spawn-depth", "0");
    expect(rows[0]).toHaveTextContent("general-purpose");
    expect(rows[0]).toHaveTextContent("2m");
    expect(rows[0]).toHaveTextContent("194.2k tok");
    expect(rows[1]).toHaveAttribute("data-spawn-depth", "1");
    expect(rows[1]).toHaveTextContent("fork");
    expect(rows[1]).toHaveTextContent("Searching");
    expect(rows[2]).toHaveAttribute("data-task-kind", "shell");
    expect(rows[3]).toHaveAttribute("data-task-kind", "monitor");

    const link = within(rows[0]).getByRole("link", { name: "Waiting on bench terminal output" });
    expect(link).toHaveAttribute("href", "/timeline/sess-child-1");
  });

  it("shows fallback count when only pendingBackgroundAgentCount is present", () => {
    render(
      <MemoryRouter>
        <BackgroundTaskRoster delegation={null} pendingBackgroundAgentCount={3} nowMs={Date.now()} />
      </MemoryRouter>,
    );
    expect(screen.getByTestId("session-background-roster")).toHaveTextContent(
      "Waiting for 3 background agents",
    );
  });
});

describe("BackgroundTaskFrontier", () => {
  it("renders nothing when there are no active delegation items", () => {
    const { container } = render(
      <MemoryRouter>
        <BackgroundTaskFrontier delegation={null} pendingBackgroundAgentCount={2} nowMs={Date.now()} />
      </MemoryRouter>,
    );
    expect(container).toBeEmptyDOMElement();
  });

  it("renders active agents and shells expanded by default on the timeline spine", () => {
    const nowMs = Date.parse("2026-12-03T18:20:00Z");
    const delegation = {
      state: "pending",
      count: 3,
      kinds: { subagent: 2, shell: 1 },
      blocks_parent: false,
      source: "native",
      observed_at: "2026-12-03T18:19:55Z",
      valid_until: "2026-12-03T18:21:00Z",
      items: [
        {
          id: "agent-a1",
          kind: "subagent",
          status: "running",
          description: "Fix g55 cube-side data jobs",
          agent_type: "general-purpose",
          session_id: "sess-a1",
          started_at: "2026-12-03T18:00:00Z",
          native_progress: {
            status: "running",
            step_label: "Watching drive_mirror.py run progress",
            tokens: 240_100,
            tool_count: 128,
            duration_ms: 1_200_000,
          },
        },
        {
          id: "agent-a2",
          kind: "subagent",
          status: "waiting",
          parent_agent_id: "agent-a1",
          is_fork: true,
          description: "Wait for hdr container rebuild",
          agent_type: "Explore",
          session_id: "sess-a2",
          started_at: "2026-12-03T18:01:00Z",
          native_progress: {
            status: "waiting",
            step_label: "Waiting on 1 shell",
            tokens: 18_400,
            tool_count: 12,
          },
        },
        {
          id: "shell-s1",
          kind: "shell",
          status: "running",
          description: "Run baseline control-plane test suite",
          started_at: "2026-12-03T18:12:00Z",
          native_progress: {
            status: "running",
            step_label: "pytest tests/control_plane/ -q",
          },
        },
      ],
    } as NonNullable<Parameters<typeof BackgroundTaskFrontier>[0]["delegation"]>;

    render(
      <MemoryRouter>
        <BackgroundTaskFrontier delegation={delegation} pendingBackgroundAgentCount={2} nowMs={nowMs} />
      </MemoryRouter>,
    );

    const frontier = screen.getByTestId("session-background-frontier");
    expect(frontier).toHaveTextContent("Running now");
    expect(frontier).toHaveTextContent("2 agents (1 running, 1 waiting) · 1 shell");

    const rows = within(frontier).getAllByTestId("session-background-frontier-item");
    expect(rows).toHaveLength(3);
    expect(rows[0]).toHaveTextContent("Fix g55 cube-side data jobs");
    expect(rows[0]).toHaveTextContent("Watching drive_mirror.py run progress");
    expect(rows[0]).toHaveTextContent("20m");
    expect(rows[0]).toHaveTextContent("↓240.1k");
    expect(rows[0]).toHaveTextContent("128t");
    expect(within(rows[0]).getByRole("link", { name: "Fix g55 cube-side data jobs" })).toHaveAttribute(
      "href",
      "/timeline/sess-a1",
    );

    expect(rows[1]).toHaveAttribute("data-spawn-depth", "1");
    expect(rows[1]).toHaveAttribute("data-task-status", "waiting");
    expect(rows[1]).toHaveTextContent("fork");

    // Unlinked shell row toggles detail expansion on click
    const shellButton = within(rows[2]).getByRole("button");
    expect(shellButton).toHaveAttribute("aria-expanded", "false");
    fireEvent.click(shellButton);
    expect(shellButton).toHaveAttribute("aria-expanded", "true");
    expect(rows[2]).toHaveClass("is-detail-open");
  });

  it("caps inline rows at 6 and expands remaining background shells on demand", () => {
    const nowMs = Date.parse("2026-12-03T18:20:00Z");
    const items = Array.from({ length: 8 }, (_, idx) => ({
      id: `shell-${idx + 1}`,
      kind: "shell",
      status: "running",
      description: `Background shell ${idx + 1}`,
      started_at: "2026-12-03T18:15:00Z",
    }));
    const delegation = {
      state: "pending",
      count: 8,
      kinds: { shell: 8 },
      blocks_parent: false,
      source: "native",
      observed_at: "2026-12-03T18:19:55Z",
      valid_until: "2026-12-03T18:21:00Z",
      items,
    } as NonNullable<Parameters<typeof BackgroundTaskFrontier>[0]["delegation"]>;

    render(
      <MemoryRouter>
        <BackgroundTaskFrontier delegation={delegation} pendingBackgroundAgentCount={0} nowMs={nowMs} />
      </MemoryRouter>,
    );

    const frontier = screen.getByTestId("session-background-frontier");
    expect(within(frontier).getAllByTestId("session-background-frontier-item")).toHaveLength(6);
    const overflowBtn = screen.getByTestId("session-background-frontier-overflow");
    expect(overflowBtn).toHaveTextContent("+ 2 more");

    fireEvent.click(overflowBtn);
    expect(within(frontier).getAllByTestId("session-background-frontier-item")).toHaveLength(8);
    expect(overflowBtn).toHaveTextContent("Show fewer");
  });

  it("switches heading to Waiting when all active items are waiting", () => {
    const nowMs = Date.parse("2026-12-03T18:20:00Z");
    const delegation = {
      state: "pending",
      count: 1,
      kinds: { subagent: 1 },
      blocks_parent: false,
      source: "native",
      observed_at: "2026-12-03T18:19:55Z",
      valid_until: "2026-12-03T18:21:00Z",
      items: [
        {
          id: "agent-w1",
          kind: "subagent",
          status: "waiting",
          description: "Wait for container health",
          session_id: "sess-w1",
          started_at: "2026-12-03T18:01:00Z",
        },
      ],
    } as NonNullable<Parameters<typeof BackgroundTaskFrontier>[0]["delegation"]>;

    render(
      <MemoryRouter>
        <BackgroundTaskFrontier delegation={delegation} pendingBackgroundAgentCount={1} nowMs={nowMs} />
      </MemoryRouter>,
    );

    expect(screen.getByTestId("session-background-frontier")).toHaveTextContent("Waiting");
    expect(screen.getByTestId("session-background-frontier")).not.toHaveTextContent("Running now");
  });
});
