import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { BackgroundWorkLine, summarizeRunningWork } from "../BackgroundTaskRoster";
import type { SessionStateFacts } from "@/shared/api/agents";

type Delegation = NonNullable<SessionStateFacts["delegation"]>;
type Task = NonNullable<Delegation["items"]>[number];

const NOW = Date.parse("2026-04-15T16:12:00Z");

function delegation(items: Task[], extra: Partial<Delegation> = {}): Delegation {
  return { state: "pending", valid_until: "2026-04-15T16:13:30Z", count: items.length, items, ...extra } as Delegation;
}

const agentRoot: Task = {
  id: "agent-root",
  kind: "agent",
  status: "waiting",
  agent_type: "general-purpose",
  description: "Waiting on bench terminal output",
  started_at: "2026-04-15T16:10:00Z",
  session_id: "sess-child-1",
  native_progress: { status: "waiting", step_label: "Waiting for gate result", tokens: 194_200 },
} as Task;

const agentNested: Task = {
  id: "agent-nested",
  kind: "agent",
  status: "running",
  agent_type: "Explore",
  parent_agent_id: "root",
  spawn_depth: 2,
  description: "Inspect parser subagents loader",
  started_at: "2026-04-15T16:11:00Z",
  session_id: "sess-child-2",
  native_progress: { status: "running", current_tool: "Grep", step_label: "Searching" },
} as Task;

const shell: Task = {
  id: "shell-1",
  kind: "shell",
  status: "running",
  description: "Run cargo test",
  started_at: "2026-04-15T16:11:30Z",
} as Task;

const monitor: Task = {
  id: "mon-1",
  kind: "monitor",
  status: "running",
  description: "Watch canary promotion",
  started_at: "2026-04-15T16:11:00Z",
} as Task;

function renderLine(props: Partial<Parameters<typeof BackgroundWorkLine>[0]> & { delegation: Delegation | null }) {
  return render(
    <MemoryRouter>
      <BackgroundWorkLine nowMs={NOW} {...props} />
    </MemoryRouter>,
  );
}

describe("summarizeRunningWork", () => {
  it("counts agents, commands and monitors, rolling owned commands up under their agent", () => {
    expect(summarizeRunningWork([agentRoot, agentNested, shell, monitor], 0)).toBe(
      "2 agents (1 waiting), 1 command, 1 monitor",
    );
    const owned = { ...shell, id: "cmd-owned", parent_agent_id: "root" } as Task;
    expect(summarizeRunningWork([agentRoot, owned], 0)).toBe("1 agent (1 waiting)");
  });

  it("hides internal tasks and falls back to the pending agent count", () => {
    const internal = { ...agentNested, id: "internal", internal: true } as Task;
    expect(summarizeRunningWork([internal], 2)).toBe("2 agents running");
    expect(summarizeRunningWork([], 1)).toBe("1 agent running");
  });

  it("labels untyped items as tasks rather than agents", () => {
    const other = { id: "x", kind: "other", status: "running", description: "Thing" } as Task;
    expect(summarizeRunningWork([other], 0)).toBe("1 task running");
  });
});

describe("BackgroundWorkLine", () => {
  it.each([["claude", "pending", true], ["claude", "unknown", false], ["codex", "pending", false]] as const)(
    "scopes the wake hint to tracked Claude shells (%s, %s)", (provider, state, visible) => {
      renderLine({ provider, delegation: delegation([shell], { state, kinds: { shell: 1 } }) });
      fireEvent.click(screen.getByTestId("session-background-work-toggle"));
      expect(Boolean(screen.queryByText(/can resume automatically/))).toBe(visible);
    },
  );
  it("renders nothing when nothing runs in the background", () => {
    const { container } = renderLine({ delegation: null, pendingBackgroundAgentCount: 0 });
    expect(container.firstChild).toBeNull();
  });

  it("is one closed line of counts, and Show opens one row per item with links only where there is a session", () => {
    renderLine({ delegation: delegation([agentRoot, agentNested, shell, monitor]) });
    const toggle = screen.getByTestId("session-background-work-toggle");
    expect(toggle).toHaveTextContent("Background");
    expect(toggle).toHaveTextContent("2 agents (1 waiting), 1 command, 1 monitor");
    expect(toggle).toHaveTextContent("Show");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByTestId("session-background-work-list")).not.toBeInTheDocument();

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    const rows = within(screen.getByTestId("session-background-work-list")).getAllByTestId("session-background-work-item");
    expect(rows).toHaveLength(4);
    expect(rows[0]).toHaveAttribute("data-task-status", "waiting");
    expect(rows[1]).toHaveAttribute("data-spawn-depth", "1");
    expect(rows[1]).toHaveTextContent("Searching");
    expect(rows[2]).toHaveAttribute("data-task-kind", "command");
    expect(rows[3]).toHaveAttribute("data-task-kind", "monitor");
    expect(within(rows[0]).getByRole("link", { name: "Waiting on bench terminal output" })).toHaveAttribute(
      "href",
      "/timeline/sess-child-1",
    );
    expect(within(rows[2]).queryByRole("link")).toBeNull();
    // Glance information only: no agent type or token counts in the list.
    expect(rows[0]).not.toHaveTextContent("general-purpose");
    expect(rows[0]).not.toHaveTextContent("tok");

    fireEvent.keyDown(document, { key: "Escape" });
    expect(screen.queryByTestId("session-background-work-list")).not.toBeInTheDocument();
  });

  it("shows aggregate-only work as a count it cannot open", () => {
    renderLine({ delegation: { state: "pending", valid_until: "2026-04-15T16:13:30Z", count: 2, items: null } as Delegation });
    const toggle = screen.getByTestId("session-background-work-toggle");
    expect(toggle).toHaveTextContent("2 background tasks running");
    expect(toggle).toBeDisabled();
    expect(toggle).not.toHaveTextContent("Show");
  });

  it("shows queued assignments without promoting stale progress to running", () => {
    renderLine({ delegation: delegation([{ ...agentNested, status: "queued" }]) });
    const toggle = screen.getByTestId("session-background-work-toggle");
    expect(toggle).not.toHaveTextContent("running");
    fireEvent.click(toggle);
    const row = screen.getByTestId("session-background-work-item");
    expect(row).toHaveAttribute("data-task-status", "queued");
    expect(row).toHaveTextContent("queued");
    expect(row).not.toHaveTextContent("Searching");
  });

  it("keeps a stopped worker distinct from successful work", () => {
    const stopped = { ...shell, kind: "agent", status: "stopped", ended_at: "2026-04-15T16:11:40Z" };
    renderLine({ delegation: delegation([agentNested], { recent_items: [stopped] }) });
    fireEvent.click(screen.getByTestId("session-background-work-toggle"));
    expect(screen.getAllByTestId("session-background-work-item")[1]).toHaveAttribute("data-task-status", "cancelled");
    expect(screen.getByTestId("session-background-work-summary")).not.toHaveTextContent("1 done");
  });

  it("leads with a failure in red words and lists work that finished in this batch", () => {
    const failed = { ...shell, id: "shell-failed", status: "failed", description: "Smoke test run" } as Task;
    const finished = {
      ...agentNested,
      id: "agent-done",
      parent_agent_id: null,
      description: "Update fixture snapshots",
      status: "completed",
      ended_at: "2026-04-15T16:11:40Z",
    } as Task;
    const older = { ...finished, id: "agent-older", ended_at: "2026-04-15T15:00:00Z" } as Task;
    renderLine({ delegation: delegation([agentNested, failed], { recent_items: [finished, older] }) });
    const summary = screen.getByTestId("session-background-work-summary");
    expect(summary).toHaveTextContent("1 failed: Smoke test run");
    expect(summary).toHaveTextContent("1 done");

    fireEvent.click(screen.getByTestId("session-background-work-toggle"));
    const rows = screen.getAllByTestId("session-background-work-item");
    expect(rows.map((row) => row.getAttribute("data-task-status"))).toEqual(["failed", "running", "done"]);
    expect(rows[2]).toHaveTextContent("Update fixture snapshots");
    expect(screen.queryByText("agent-older")).toBeNull();
  });

  it("says how old the information is once the evidence lapses", () => {
    renderLine({
      delegation: delegation([agentNested], {
        observed_at: "2026-04-15T16:00:00Z",
        valid_until: "2026-04-15T16:05:00Z",
      }),
    });
    const toggle = screen.getByTestId("session-background-work-toggle");
    expect(toggle.className).toContain("is-stale");
    expect(toggle).toHaveTextContent("no update since");
  });

  it("says how long the oldest running piece has run, so a hung command is visible closed", () => {
    // The 2026-12-10 incident: two commands the agent backgrounded, hung for hours.
    const hungA = { ...shell, id: "call-a", description: "bun raycast probe", started_at: "2026-04-15T06:16:00Z" } as Task;
    const hungB = { ...shell, id: "call-b", description: "bun tile scan", started_at: "2026-04-15T06:15:00Z" } as Task;
    renderLine({
      delegation: delegation([hungA, hungB], {
        summary: "2 commands running",
        observed_at: "2026-04-15T16:11:30Z",
        valid_until: "2026-04-15T16:13:30Z",
      }),
    });
    expect(screen.getByTestId("session-background-work-summary")).toHaveTextContent(
      /^2 commands running · longest 9h 57m$/,
    );
    // Lapsed evidence claims no age: the line says how old the report is instead.
    renderLine({
      delegation: delegation([hungA], {
        observed_at: "2026-04-15T15:00:00Z",
        valid_until: "2026-04-15T15:02:00Z",
      }),
    });
    expect(screen.getAllByTestId("session-background-work-longest")).toHaveLength(1);
  });

  it("shows the server's count, so the line and the session's label agree", () => {
    const leftover = { ...shell, id: "b2rtflt7z", parent_agent_id: "agent-root" } as Task;
    renderLine({
      delegation: delegation([shell, agentRoot, leftover], {
        state: "unknown",
        summary: "Last observed: 2 commands running (1 left by a finished agent)",
        observed_at: "2026-04-15T15:30:00Z",
        valid_until: "2026-04-15T16:00:00Z",
      }),
    });
    const toggle = screen.getByTestId("session-background-work-toggle");
    expect(screen.getByTestId("session-background-work-summary")).toHaveTextContent(
      /^Last observed: 2 commands running \(1 left by a finished agent\) · no update since/,
    );
    expect(toggle.className).toContain("is-stale");

    // Opened, the list says the same and its rows claim nothing is running.
    fireEvent.click(toggle);
    expect(screen.getByRole("region", { name: "Background work" })).toHaveTextContent(
      "Last observed: 2 commands running (1 left by a finished agent) · no update since",
    );
    const rows = screen.getAllByTestId("session-background-work-item");
    expect(rows.map((row) => row.getAttribute("data-task-status"))).toEqual(["unknown", "unknown", "unknown"]);
  });

  it("rides inline without a label column and still opens the list", () => {
    renderLine({
      delegation: delegation([shell], { summary: "1 command running", observed_at: "2026-04-15T16:11:30Z", valid_until: "2026-04-15T16:13:30Z" }),
      inline: true,
    });
    const toggle = screen.getByTestId("session-background-work-toggle");
    expect(toggle).toHaveTextContent("1 command running");
    expect(toggle).not.toHaveTextContent("Background");
    expect(toggle).toHaveTextContent(/Show$/);
    expect(toggle).toHaveAttribute("aria-expanded", "false");

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(toggle).toHaveTextContent(/Hide$/);
    const rows = screen.getAllByTestId("session-background-work-item");
    expect(rows).toHaveLength(1);
    expect(rows[0]).toHaveTextContent("Run cargo test");
  });

  it("keeps only what the NOW headline does not say when the headline already counts the work", () => {
    const failed = { ...shell, id: "sh-failed", status: "failed", description: "Replay the sweep" };
    renderLine({
      delegation: delegation([shell, failed], {
        summary: "1 command running",
        observed_at: "2026-04-15T16:11:30Z",
        valid_until: "2026-04-15T16:13:30Z",
      }),
      inline: true,
      countsInHeadline: true,
    });
    const toggle = screen.getByTestId("session-background-work-toggle");
    expect(toggle).not.toHaveTextContent("1 command running");
    expect(screen.queryByTestId("session-background-work-longest")).toBeNull();
    expect(toggle).toHaveTextContent("1 failed: Replay the sweep");
    expect(toggle).toHaveTextContent(/Show$/);
  });

  it("asks once before stopping background work, and offers it only when given a way to stop", () => {
    const onStopAll = vi.fn();
    const { rerender } = renderLine({ delegation: delegation([agentNested]), onStopAll });
    fireEvent.click(screen.getByTestId("session-background-work-toggle"));
    fireEvent.click(screen.getByTestId("session-background-stop"));
    expect(onStopAll).not.toHaveBeenCalled();
    fireEvent.click(screen.getByTestId("session-background-stop-confirm"));
    expect(onStopAll).toHaveBeenCalledTimes(1);

    rerender(
      <MemoryRouter>
        <BackgroundWorkLine nowMs={NOW} delegation={delegation([agentNested])} />
      </MemoryRouter>,
    );
    expect(screen.queryByTestId("session-background-stop")).toBeNull();
  });
});
