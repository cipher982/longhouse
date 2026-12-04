import { fireEvent, render, screen, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { TimelinePane } from "../TimelinePane";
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

const message = (id: number, role: "user" | "assistant", text: string): TimelineItem => ({
  kind: "message",
  event: event(id, { role, content_text: text }),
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

function pane(items: TimelineItem[]) {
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
    />
  );
}

const working: TimelineItem[] = [
  message(1, "user", "Find out why the parity run failed."),
  thought(2, "The logs should say whether it ran out of disk."),
  bash(3, "df -h /mnt/data", "Filesystem 100%"),
  bash(4, "tail -n 50 run.log", null),
];

describe("work window", () => {
  it("shows the newest thoughts and calls of the work at the end, closed", () => {
    render(pane(working));
    const box = screen.getByTestId("session-work-window");
    expect(box).toHaveTextContent("The logs should say whether it ran out of disk.");
    expect(box).toHaveTextContent("df -h /mnt/data");
    expect(box).toHaveTextContent("tail -n 50 run.log");
    expect(within(box).getByText("tail -n 50 run.log").closest(".tl-work-window__entry")).toHaveClass("is-running");
  });

  it("opens the work row on click and steps aside while it is open", () => {
    render(pane(working));
    fireEvent.click(screen.getByTestId("session-work-window"));
    expect(screen.getByTestId("session-work-row")).toHaveClass("is-expanded");
    expect(screen.queryByTestId("session-work-window")).not.toBeInTheDocument();
  });

  it("is gone once a reply follows the work", () => {
    render(pane([...working.slice(0, 3), message(9, "assistant", "The disk filled up.")]));
    expect(screen.getByTestId("session-work-row")).toBeInTheDocument();
    expect(screen.queryByTestId("session-work-window")).not.toBeInTheDocument();
  });

  it("adds a new line without remounting the ones already shown", () => {
    const view = render(pane(working.slice(0, 3)));
    const first = within(screen.getByTestId("session-work-window")).getByText("df -h /mnt/data");
    expect(first.closest(".tl-work-window__entry")).not.toHaveClass("is-new");
    view.rerender(pane(working));
    const box = screen.getByTestId("session-work-window");
    expect(within(box).getByText("df -h /mnt/data")).toBe(first);
    expect(within(box).getByText("tail -n 50 run.log").closest(".tl-work-window__entry")).toHaveClass("is-new");
  });
});
