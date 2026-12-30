import { useState } from "react";
import { fireEvent, render, screen, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { TimelinePane } from "../TimelinePane";
import type { TimelineLiveness } from "../RunningCallRow";
import { saidOf } from "@/shared/session/model/agentTail";
import { makeSessionStateFacts } from "@/shared/test/sessionState";
import type { TimelineItem, ToolInteraction } from "@/shared/session/model";
import type { AgentEvent } from "@/shared/api/agents";
import { servedShellText } from "@/shared/test/servedCallText";

function event(id: number, overrides: Partial<AgentEvent>): AgentEvent {
  return {
    id,
    role: "assistant",
    content_text: null,
    tool_name: null,
    tool_input_json: null,
    tool_output_text: null,
    tool_call_id: null,
    timestamp: `2026-04-15T16:10:${String(id).padStart(2, "0")}Z`,
    in_active_context: true,
    ...overrides,
  };
}

const message = (id: number, role: "user" | "assistant", text: string, over: Partial<AgentEvent> = {}): TimelineItem => ({
  kind: "message",
  event: event(id, { role, content_text: text, ...over }),
});

const thought = (id: number, text: string): TimelineItem => ({
  kind: "reasoning",
  event: event(id, { role: "system", interaction_kind: "provider_reasoning", content_text: text }),
});

function bash(id: number, command: string, output: string | null): TimelineItem {
  const input = { command };
  const callEvent = event(id, {
    tool_name: "Bash",
    tool_input_json: input,
    ...servedShellText(input),
    tool_call_id: `tc-${id}`,
    tool_call_state: output == null ? "running" : "completed",
  });
  const resultEvent =
    output == null ? null : event(id + 50, { role: "tool", tool_name: "Bash", tool_output_text: output, tool_call_id: `tc-${id}` });
  const interaction: ToolInteraction = {
    key: `id:tc-${id}`,
    toolName: "Bash",
    callEvent,
    resultEvent,
    pairing: resultEvent ? "id" : "pending",
    anchorId: id,
    timestamp: callEvent.timestamp,
    presentation: null,
  };
  return { kind: "tool", interaction };
}

const working: TimelineLiveness = {
  facts: makeSessionStateFacts({ activity: "executing", activityValidUntil: "2999-01-01T00:00:00Z", access: "live_control" }),
  host: "cube-ws",
};

function pane(items: TimelineItem[], liveness: TimelineLiveness | null = null) {
  return (
    <TimelinePane
      items={items}
      totalEntries={items.length}
      loadedEntries={items.length}
      abandonedEvents={0}
      showAbandonedBranches={false}
      onShowAbandonedBranchesChange={vi.fn()}
      hasPreviousPage={false}
      isFetchingPreviousPage={false}
      onFetchPreviousPage={vi.fn()}
      loading={false}
      error={null}
      selectedKey={null}
      onSelectKey={vi.fn()}
      provider="claude"
      liveness={liveness}
    />
  );
}

const turn: TimelineItem[] = [
  message(1, "user", "Find out why the parity run failed."),
  thought(2, "The logs should say whether it ran out of disk."),
  bash(3, "df -h /mnt/data", "Filesystem 100%"),
  bash(4, "tail -n 50 run.log", null),
];

describe("work window", () => {
  it("shows the newest thought over the calls, the running one marked", () => {
    render(pane(turn));
    const box = screen.getByTestId("session-work-window");
    const said = within(box).getByTestId("session-work-said");
    expect(said).toHaveTextContent("The logs should say whether it ran out of disk.");
    expect(said.querySelector(".tl-work-window__said--thought")).not.toBeNull();
    expect(box).toHaveTextContent("df -h /mnt/data");
    expect(within(box).getByText("tail -n 50 run.log").closest(".tl-work-window__call")).toHaveClass("is-running");
    expect(within(box).getByText("df -h /mnt/data").closest(".tl-work-window__call")).toHaveClass("is-ok");
  });

  it("is all calls until the agent says something", () => {
    render(pane([turn[0], turn[2], turn[3]]));
    const box = screen.getByTestId("session-work-window");
    expect(box).not.toHaveClass("has-said");
    expect(within(box).queryByTestId("session-work-said")).toBeNull();
  });

  it("is as tall as its calls, up to three lines, and never shrinks", () => {
    const { rerender } = render(pane([turn[0], turn[2]]));
    const height = () => parseFloat(screen.getByTestId("session-work-window").style.height);
    const one = height();
    rerender(pane([turn[0], turn[2], turn[3]]));
    const two = height();
    expect(two).toBeGreaterThan(one);
    const many = [turn[0], bash(20, "ls", "a"), bash(21, "ls b", "b"), bash(22, "ls c", "c"), bash(23, "ls d", null)];
    rerender(pane(many));
    const three = height();
    expect(three).toBeGreaterThan(two);
    rerender(pane([...many.slice(0, 4), bash(23, "ls d", "d"), bash(24, "ls e", null)]));
    expect(height()).toBe(three);
  });

  it("leaves what runs now to the live line and takes a call in when it returns", () => {
    const burst = Array.from({ length: 3 }, (_, i) => bash(20 + i, `make part-${i}`, null));
    const view = render(pane([turn[0], bash(10, "make setup", "ok"), ...burst], working));
    const line = () => screen.getByTestId("session-live-line");
    // Oldest first: that is the one the agent has waited on longest.
    expect(line()).toHaveTextContent("make part-0");
    expect(line()).toHaveTextContent("+2 more running");
    expect(screen.getByTestId("session-work-row")).toHaveAttribute("data-action-count", "1");
    expect(screen.getByTestId("session-work-row")).not.toHaveTextContent("make part");
    view.rerender(pane([turn[0], bash(10, "make setup", "ok"), bash(20, "make part-0", "done"), ...burst.slice(1)], working));
    expect(line()).toHaveTextContent("make part-1");
    expect(within(screen.getByTestId("session-work-window")).getByText("make part-0")).toBeInTheDocument();
  });

  it("draws `$` before the command only, and the description as text", () => {
    const described = bash(20, "ssh cube 'systemctl start mnt-storage.mount'", "ok");
    if (described.kind !== "tool") throw new Error("fixture");
    Object.assign(described.interaction.callEvent!, { tool_intent: "Mount the drive", tool_intent_source: "authored" });
    render(pane([turn[0], described]));
    const why = within(screen.getByTestId("session-work-window")).getByText("Mount the drive");
    const row = why.closest(".tl-work-window__call")!;
    expect(row.querySelector(".tl-work-window__icon")!.nextElementSibling).toHaveTextContent("ssh cube 'systemctl start mnt-storage.mount'");
    expect(why).toHaveClass("tl-work-window__why");
  });

  it("says a command that moved to the background still runs, until its task ends", () => {
    const moved = bash(20, "make bench", "Command running in background with ID: b1");
    if (moved.kind !== "tool") throw new Error("fixture");
    moved.interaction.callEvent!.background_task_id = "b1";
    const view = render(pane([turn[0], moved], working));
    expect(screen.getByTestId("session-work-row")).toHaveTextContent("still running");
    expect(screen.getByTestId("session-live-line")).toHaveAttribute("data-step", "thinking");
    const notice: TimelineItem = {
      kind: "provider_notification",
      event: event(55, { role: "system", task_notification: { task_id: "b1", status: "completed" } }),
    };
    view.rerender(pane([turn[0], moved, notice], working));
    expect(screen.getByTestId("session-work-row")).not.toHaveTextContent("still running");
  });

  it("opens the work row on click and steps aside while it is open", () => {
    render(pane(turn));
    fireEvent.click(screen.getByTestId("session-work-window"));
    expect(screen.getByTestId("session-work-row")).toHaveClass("is-expanded");
    expect(screen.queryByTestId("session-work-window")).not.toBeInTheDocument();
  });

  it("is gone once a reply follows the work", () => {
    render(pane([...turn.slice(0, 3), message(9, "assistant", "The disk filled up.")]));
    expect(screen.getByTestId("session-work-row")).toBeInTheDocument();
    expect(screen.queryByTestId("session-work-window")).not.toBeInTheDocument();
    expect(screen.getByText("The disk filled up.")).toBeInTheDocument();
  });

  it("keeps assistant commentary visible between work stretches and never folds it into work", () => {
    const items = [
      ...turn.slice(0, 3),
      message(5, "assistant", "The disk is full; checking which run filled it.", { message_phase: "commentary" }),
      bash(6, "du -sh /mnt/data/*", "120G runs"),
      message(9, "assistant", "The parity run's cache filled the disk."),
    ];
    render(pane(items));
    expect(screen.getAllByTestId("session-work-row")).toHaveLength(2);
    expect(screen.getByText("The disk is full; checking which run filled it.")).toBeInTheDocument();
    expect(screen.getByText("The parity run's cache filled the disk.")).toBeInTheDocument();
  });

  it("keeps a substantive mid-turn answer visible even when tool calls follow it", () => {
    const answer =
      "Here are plain-English answers to your questions.\n\n### 1. Memorization\nLooping over one route causes memorization; stratified sampling avoids it.";
    const items = [
      turn[0],
      message(4, "assistant", answer, { message_phase: "commentary" }),
      bash(5, "pytest tests/", "40 passed"),
      message(6, "assistant", "Tests passed and pushed."),
    ];
    render(pane(items));
    expect(screen.getByText(/Here are plain-English answers to your questions\./)).toBeInTheDocument();
    expect(screen.getByText(/Looping over one route causes memorization/)).toBeInTheDocument();
    expect(screen.getAllByTestId("session-work-row")).toHaveLength(1);
    expect(screen.getByText("Tests passed and pushed.")).toBeInTheDocument();
  });

  it("renders assistant text as a message even while the agent is still working", () => {
    const items = [...turn.slice(0, 3), message(5, "assistant", "The disk is full; checking which run filled it.")];
    const view = render(pane(items, working));
    expect(screen.queryByTestId("session-work-window")).toBeNull();
    expect(screen.getByText("The disk is full; checking which run filled it.")).toBeInTheDocument();
    view.rerender(pane([...items, bash(6, "du -sh /mnt/data/*", "120G")], working));
    expect(screen.getByText("The disk is full; checking which run filled it.")).toBeInTheDocument();
    expect(screen.getAllByTestId("session-work-row")).toHaveLength(2);
  });

  it("adds a new call without remounting the ones already shown", () => {
    const view = render(pane(turn.slice(0, 3)));
    const first = within(screen.getByTestId("session-work-window")).getByText("df -h /mnt/data");
    expect(first.closest(".tl-work-window__call")).not.toHaveClass("is-new");
    view.rerender(pane(turn));
    const box = screen.getByTestId("session-work-window");
    expect(within(box).getByText("df -h /mnt/data")).toBe(first);
    expect(within(box).getByText("tail -n 50 run.log").closest(".tl-work-window__call")).toHaveClass("is-new");
  });

  it("leads solo single-call work rows with what happened instead of '1 action'", () => {
    const described = bash(5, "pytest tests/test_timeline.py", "4 passed");
    if (described.kind === "tool" && described.interaction.callEvent) {
      described.interaction.callEvent.tool_intent = "Run timeline regression tests";
      described.interaction.callEvent.tool_intent_source = "authored";
    }
    render(pane([turn[0], described, message(9, "assistant", "All green.")]));
    const row = screen.getByTestId("session-work-row");
    expect(row).toHaveAttribute("data-action-count", "1");
    expect(row).toHaveClass("is-solo");
    expect(row).not.toHaveTextContent("1 action");
    expect(row).toHaveTextContent("Run timeline regression tests");
  });

  it("shows readable thought counts on collapsed work rows and ignores withheld empty thoughts", () => {
    const withheld = thought(10, "");
    if (withheld.kind === "reasoning") withheld.event.reasoning_withheld = true;
    const { rerender } = render(pane([turn[0], withheld, bash(3, "df -h", "ok"), bash(4, "ls", "ok"), message(9, "assistant", "Done.")]));
    const row = screen.getByTestId("session-work-row");
    expect(row).toHaveTextContent("2 actions");
    expect(row).not.toHaveTextContent("thought");

    rerender(pane([turn[0], thought(2, "Checking disk usage."), thought(11, "Checking logs."), bash(3, "df -h", "ok"), bash(4, "ls", "ok"), message(9, "assistant", "Done.")]));
    expect(screen.getByTestId("session-work-row")).toHaveTextContent("2 actions");
    expect(screen.getByTestId("session-work-row")).toHaveTextContent("2 thoughts");
  });

  it("collapses a work row after selecting and expanding a call inside it, even after items refresh", () => {
    const first = bash(3, "df -h", "Filesystem 100%");
    const second = bash(4, "du -sh /mnt/data", "120G /mnt/data");
    if (first.kind !== "tool" || second.kind !== "tool") throw new Error("fixture");
    const group: TimelineItem = {
      kind: "activity_group",
      group: {
        key: "activity:3",
        interactions: [first.interaction, second.interaction],
        timestamp: first.interaction.timestamp,
        anchorId: first.interaction.anchorId,
      },
    };
    const initialItems = [turn[0], group, message(9, "assistant", "Done.")];

    function StatefulPane({ items }: { items: TimelineItem[] }) {
      const [selectedKey, setSelectedKey] = useState<string | null>(null);
      return (
        <TimelinePane
          items={items}
          totalEntries={items.length}
          loadedEntries={items.length}
          abandonedEvents={0}
          showAbandonedBranches={false}
          onShowAbandonedBranchesChange={vi.fn()}
          hasPreviousPage={false}
          isFetchingPreviousPage={false}
          onFetchPreviousPage={vi.fn()}
          loading={false}
          error={null}
          selectedKey={selectedKey}
          onSelectKey={setSelectedKey}
          provider="codex"
          liveness={null}
        />
      );
    }

    const { container, rerender } = render(<StatefulPane items={initialItems} />);
    const workHead = () => screen.getByTestId("session-work-row").querySelector<HTMLButtonElement>("button.tl-work__head")!;

    // Level 1 -> Level 2 directly (no nested activity-group wrapper).
    fireEvent.click(workHead());
    const workRow = screen.getByTestId("session-work-row");
    expect(workRow).toHaveClass("is-expanded");
    expect(container.querySelector('[data-row-kind="activity-group"]')).toBeNull();
    const callHeads = workRow.querySelectorAll('.tl-work__list [role="button"]');
    expect(callHeads).toHaveLength(2);

    // Expanding both calls updates selectedKey; closing the first stays closed.
    fireEvent.click(callHeads[0]);
    fireEvent.click(callHeads[1]);
    expect(workRow.querySelectorAll('.tl-work__list [data-row-kind="tool"].is-expanded')).toHaveLength(2);
    fireEvent.click(callHeads[0]);
    expect(workRow.querySelectorAll('.tl-work__list [data-row-kind="tool"].is-expanded')).toHaveLength(1);

    // Clicking the work row header collapses it even though a descendant is selected.
    fireEvent.click(workHead());
    expect(screen.getByTestId("session-work-row")).not.toHaveClass("is-expanded");

    // A later transcript refresh must not pop the collapsed row back open.
    rerender(<StatefulPane items={[...initialItems]} />);
    expect(screen.getByTestId("session-work-row")).not.toHaveClass("is-expanded");
  });

  it("folds stretches longer than 16 rows behind one Show earlier button", () => {
    const calls = Array.from({ length: 18 }, (_, i) => {
      const item = bash(10 + i, `cmd-${i}`, `out-${i}`);
      if (item.kind !== "tool") throw new Error("fixture");
      return item.interaction;
    });
    const group: TimelineItem = {
      kind: "activity_group",
      group: {
        key: "activity:10",
        interactions: calls,
        timestamp: calls[0].timestamp,
        anchorId: calls[0].anchorId,
      },
    };
    render(pane([turn[0], group, message(99, "assistant", "Done.")]));
    const workRow = screen.getByTestId("session-work-row");
    fireEvent.click(workRow.querySelector("button.tl-work__head")!);

    expect(screen.getByRole("button", { name: "Show 2 earlier" })).toBeInTheDocument();
    expect(within(workRow).getAllByTestId("session-timeline-row")).toHaveLength(16);

    fireEvent.click(screen.getByRole("button", { name: "Show 2 earlier" }));
    expect(screen.queryByRole("button", { name: "Show 2 earlier" })).not.toBeInTheDocument();
    expect(within(workRow).getAllByTestId("session-timeline-row")).toHaveLength(18);
  });

  it("auto-opens a work row on an external deep link and still allows collapsing it", () => {
    const first = bash(3, "df -h", "Filesystem 100%");
    const second = bash(4, "du -sh /mnt/data", "120G /mnt/data");
    if (first.kind !== "tool" || second.kind !== "tool") throw new Error("fixture");
    const group: TimelineItem = {
      kind: "activity_group",
      group: {
        key: "activity:3",
        interactions: [first.interaction, second.interaction],
        timestamp: first.interaction.timestamp,
        anchorId: first.interaction.anchorId,
      },
    };
    render(
      <TimelinePane
        items={[turn[0], group, message(9, "assistant", "Done.")]}
        totalEntries={3}
        loadedEntries={3}
        abandonedEvents={0}
        showAbandonedBranches={false}
        onShowAbandonedBranchesChange={vi.fn()}
        hasPreviousPage={false}
        isFetchingPreviousPage={false}
        onFetchPreviousPage={vi.fn()}
        loading={false}
        error={null}
        selectedKey={`tool:${second.interaction.key}`}
        onSelectKey={vi.fn()}
        provider="codex"
        liveness={null}
      />,
    );

    const workRow = screen.getByTestId("session-work-row");
    expect(workRow).toHaveClass("is-expanded");
    expect(screen.getByText(/^input$/i)).toBeInTheDocument();

    fireEvent.click(workRow.querySelector("button.tl-work__head")!);
    expect(workRow).not.toHaveClass("is-expanded");
  });
});

describe("saidOf", () => {
  it("lifts a bold opening title and skips a withheld thought", () => {
    expect(saidOf(thought(1, "**Committing Latest Progress**  I'm staging the note."))).toMatchObject({
      kind: "thought",
      title: "Committing Latest Progress",
      text: "I'm staging the note.",
    });
    const withheld = thought(2, "");
    if (withheld.kind === "reasoning") withheld.event.reasoning_withheld = true;
    expect(saidOf(withheld)).toBeNull();
  });

  it("shows where long raw thinking is going and ignores assistant messages", () => {
    const long = `${"Reading the config. ".repeat(30)}The builder stage is declared mid-file. That is the cycle.`;
    const tail = saidOf(thought(3, long))?.text ?? "";
    expect(tail.endsWith("The builder stage is declared mid-file. That is the cycle.")).toBe(true);
    expect(tail.length).toBeLessThanOrEqual(240);
    expect(saidOf(message(4, "assistant", "Found it. The cache filled the disk."))).toBeNull();
  });

  it("tracks the tail even when a long raw thought ends with a single run-on sentence", () => {
    const runOn = `${"Earlier context sentence. ".repeat(20)}Let me do: ${"read skill://some-very-long-skill-name-here, ".repeat(8)}and finish up.`;
    const tail = saidOf(thought(5, runOn))?.text ?? "";
    expect(tail.startsWith("…")).toBe(true);
    expect(tail.endsWith("and finish up.")).toBe(true);
    expect(tail.length).toBeLessThanOrEqual(240);
  });
});
