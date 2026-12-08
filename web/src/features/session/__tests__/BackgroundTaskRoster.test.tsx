import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { BackgroundTaskRoster, BackgroundTaskRosterList, InlineBackgroundWorkCard, summarizeBackgroundRoster } from "../BackgroundTaskRoster";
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
      "2 agents (1 running, 1 waiting) · 1 command · 1 monitor",
    );

    render(
      <MemoryRouter>
        <BackgroundTaskRoster delegation={delegation} pendingBackgroundAgentCount={2} nowMs={nowMs} />
      </MemoryRouter>,
    );

    const toggle = screen.getByTestId("session-background-roster-toggle");
    expect(toggle).toHaveTextContent("2 agents (1 running, 1 waiting) · 1 command · 1 monitor");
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
    expect(rows[2]).toHaveAttribute("data-task-kind", "command");
    expect(rows[3]).toHaveAttribute("data-task-kind", "monitor");

    const link = within(rows[0]).getByRole("link", { name: "Waiting on bench terminal output" });
    expect(link).toHaveAttribute("href", "/timeline/sess-child-1");
  });

  it("hides internal tasks and nests child commands under their owning agent", () => {
    const nowMs = Date.parse("2026-04-15T16:12:00Z");
    const delegation: SessionStateFacts["delegation"] = {
      state: "pending",
      count: 1,
      items: [
        {
          id: "agent-w2",
          kind: "subagent",
          status: "waiting",
          agent_type: "general-purpose",
          description: "W2: normalizer own binary",
          started_at: "2026-04-15T16:10:00Z",
          session_id: "sess-w2",
        },
        {
          id: "cmd-nested",
          kind: "shell",
          status: "running",
          parent_agent_id: "w2",
          description: "gh run view 47703970893",
          started_at: "2026-04-15T16:11:00Z",
        },
        {
          id: "internal-prompt-suggestion",
          kind: "subagent",
          status: "running",
          description: "prompt_suggestion",
          internal: true,
        } as NonNullable<NonNullable<SessionStateFacts["delegation"]>["items"]>[number],
      ],
    };

    expect(summarizeBackgroundRoster(delegation.items!, 0)).toBe("1 agent (waiting)");
    render(
      <MemoryRouter>
        <BackgroundTaskRoster delegation={delegation} pendingBackgroundAgentCount={0} nowMs={nowMs} />
      </MemoryRouter>,
    );
    fireEvent.click(screen.getByTestId("session-background-roster-toggle"));
    const rows = within(screen.getByTestId("session-background-roster-list")).getAllByTestId("session-background-roster-item");
    expect(rows).toHaveLength(2);
    expect(rows[0]).toHaveTextContent("W2: normalizer own binary");
    expect(rows[0]).toHaveTextContent("Waiting on 1 command");
    expect(rows[1]).toHaveAttribute("data-spawn-depth", "1");
    expect(rows[1]).toHaveAttribute("data-task-kind", "command");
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

  it("labels untyped 'other' items as tasks rather than miscounting them as agents", () => {
    const items = [
      { id: "t1", kind: "other", status: "running", description: "Mystery task" },
      { id: "a1", kind: "subagent", status: "running", description: "Security review" },
    ] as NonNullable<NonNullable<SessionStateFacts["delegation"]>["items"]>;
    expect(summarizeBackgroundRoster(items, 0)).toBe("1 agent · 1 task");
  });

  it("renders InlineBackgroundWorkCard expanded by default and collapses on toggle", () => {
    const onUserToggle = vi.fn();
    const delegation: SessionStateFacts["delegation"] = {
      state: "pending",
      count: 2,
      valid_until: new Date(Date.now() + 60_000).toISOString(),
      items: [
        {
          id: "a1",
          kind: "subagent",
          status: "running",
          agent_type: "general-purpose",
          description: "Security review of Longhouse",
          session_id: "sess-sec",
          native_progress: {
            status: "thinking",
            step_label: "Check run_id path joins",
            tool_count: 64,
            tokens: 180_000,
          },
        },
        {
          id: "a2",
          kind: "subagent",
          status: "running",
          parent_agent_id: "a1",
          spawn_depth: 2,
          agent_type: "general-purpose",
          description: "Secrets and supply chain scan",
          native_progress: {
            status: "running",
            step_label: "Scan git history",
            tool_count: 28,
          },
        },
      ],
    };

    render(
      <MemoryRouter>
        <InlineBackgroundWorkCard delegation={delegation} onUserToggle={onUserToggle} />
      </MemoryRouter>,
    );

    const card = screen.getByTestId("session-timeline-background-work");
    expect(card).toHaveTextContent("2 agents");
    expect(card).toHaveTextContent("Security review of Longhouse");
    expect(card).toHaveTextContent("Check run_id path joins");
    expect(card).toHaveTextContent("64 tools");
    expect(card).toHaveTextContent("Secrets and supply chain scan");
    expect(screen.getByTestId("session-background-roster-list")).toBeInTheDocument();

    fireEvent.click(screen.getByTestId("session-timeline-background-work-toggle"));
    expect(onUserToggle).toHaveBeenCalledTimes(1);
    expect(screen.queryByTestId("session-background-roster-list")).not.toBeInTheDocument();
  });

  it("renders aggregate-only pending delegation when count > 0 without itemized tasks", () => {
    const delegation: SessionStateFacts["delegation"] = {
      state: "pending",
      count: 3,
      kinds: { subagent: 2, shell: 1 },
      valid_until: new Date(Date.now() + 60_000).toISOString(),
      items: [],
    };
    render(
      <MemoryRouter>
        <InlineBackgroundWorkCard delegation={delegation} />
      </MemoryRouter>,
    );
    const card = screen.getByTestId("session-timeline-background-work");
    expect(card).toHaveTextContent("2 agents · 1 command");
    expect(card).toHaveTextContent("running in background");
    expect(screen.queryByTestId("session-timeline-background-work-toggle")).not.toBeInTheDocument();
  });

  it("surfaces failed task status tone and expands metadata on unlinked rows", () => {
    const delegation: SessionStateFacts["delegation"] = {
      state: "pending",
      count: 1,
      valid_until: new Date(Date.now() + 60_000).toISOString(),
      items: [
        {
          id: "task-err-1",
          kind: "subagent",
          status: "failed",
          model: "claude-opus-4-6",
          description: "Run billing audit",
          native_progress: {
            status: "failed",
            current_tool: "Bash",
            step_label: "Stripe webhook check failed",
          },
        },
      ],
    };
    render(
      <MemoryRouter>
        <BackgroundTaskRosterList delegation={delegation} nowMs={Date.now()} />
      </MemoryRouter>,
    );
    const row = screen.getByTestId("session-background-roster-item");
    expect(row).toHaveAttribute("data-task-status", "failed");
    fireEvent.click(row.querySelector("button")!);
    expect(row).toHaveTextContent("claude-opus-4-6");
    expect(row).toHaveTextContent("tool: Bash");
    expect(row).toHaveTextContent("id: task-err-1");
  });
});
