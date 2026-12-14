import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type { AgentEvent, SessionGoal } from "@/shared/api/agents";
import type { TimelineItem } from "@/shared/session/model";
import { SessionGoalPopover } from "../SessionGoalPopover";
import { MessageRow } from "../timeline/TimelineMessageRow";
import { buildTimelineRows } from "../timeline/buildTimelineRows";
import { presentTranscript } from "@/shared/session/model/presentTranscript";
import { renderItem } from "@/embeds/ios-transcript/rows";

function userEvent(overrides: Partial<AgentEvent>): AgentEvent {
  return {
    id: 1,
    role: "user",
    content_text: "/goal convert the codebase to Rust",
    tool_name: null,
    tool_input_json: null,
    tool_output_text: null,
    tool_call_id: null,
    timestamp: "2026-12-14T15:52:10Z",
    input_origin: { authored_via: "longhouse", client_request_id: "req-1" },
    ...overrides,
  };
}

function assistantEvent(overrides: Partial<AgentEvent>): AgentEvent {
  return {
    id: 2,
    role: "assistant",
    content_text: "All crates converted.\n\n<!-- GOAL_COMPLETE -->",
    tool_name: null,
    tool_input_json: null,
    tool_output_text: null,
    tool_call_id: null,
    timestamp: "2026-12-14T19:33:10Z",
    ...overrides,
  };
}

describe("Slash command bubble, receipt, tooltip, and goal end divider (Web)", () => {
  it("renders a gold command chip, confirmed receipt, and hover description for a confirmed command", () => {
    render(
      <MessageRow
        event={userEvent({
          item: {
            command: {
              name: "goal",
              description: "Intended to run for a long time without user input.",
              recognized: true,
            },
          },
        })}
        renderMedia={false}
        provider="antigravity"
      />,
    );

    expect(screen.getByTestId("session-command-chip")).toHaveTextContent("/goal");
    expect(screen.getByTestId("session-input-origin-longhouse")).toHaveTextContent(
      "✓ Antigravity ran /goal",
    );
    const tip = screen.getByTestId("session-command-tooltip");
    expect(tip).toHaveTextContent("Antigravity /goal");
    expect(tip).toHaveTextContent("Intended to run for a long time without user input.");
    expect(tip).toHaveTextContent("Confirmed by Antigravity's session log");
  });

  it("renders an amber warning when the provider recorded a command as unrecognized text", () => {
    render(
      <MessageRow
        event={userEvent({
          content_text: "/gaol convert the codebase to Rust",
          item: {
            command: {
              name: "gaol",
              recognized: false,
            },
          },
        })}
        renderMedia={false}
        provider="antigravity"
      />,
    );

    expect(screen.getByTestId("session-command-chip")).toHaveClass("tl-cmd-chip--warn");
    expect(screen.getByTestId("session-input-origin-longhouse")).toHaveTextContent(
      "⚠ Antigravity read this as text, not a command",
    );
  });

  it("strips standalone GOAL_COMPLETE markers and pairs duration and turns into the GoalEndRow", () => {
    const items: TimelineItem[] = [
      {
        kind: "message",
        event: userEvent({
          id: 1,
          item: { command: { name: "goal", recognized: true } },
        }),
      },
      {
        kind: "message",
        event: assistantEvent({
          id: 2,
          content_text: "Step 1 done.",
          timestamp: "2026-12-14T16:30:00Z",
        }),
      },
      {
        kind: "message",
        event: assistantEvent({
          id: 3,
          content_text: "All crates converted.\n\n<!-- GOAL_COMPLETE -->",
          timestamp: "2026-12-14T19:33:10Z",
          item: { goal_end: "complete" },
        }),
      },
    ];

    const { rows } = buildTimelineRows({
      filteredItems: items,
      foldsWork: false,
      livePreviewStart: items.length,
      placedOutbox: [],
      tailOutbox: [],
      previewPrecedesSend: () => false,
      savedReplyPrecedesSend: () => false,
      tailPosition: () => 0,
      messageRowKey: (ev) => ev.id,
      foldIdentity: (item) => (item.kind === "message" ? String(item.event.id) : ""),
      lastProgressIndex: -1,
      selectedKey: null,
      onSelectKey: () => undefined,
      expandedTools: new Set(),
      expandedGroups: new Set(),
      toggleTool: () => undefined,
      toggleGroup: () => undefined,
      renderMedia: false,
      provider: "antigravity",
      liveness: null,
      subagentByTaskKey: new Map(),
      narration: { trail: new Set(), thoughtTimes: new Map() },
    });

    const { container } = render(<div>{rows}</div>);
    expect(container.textContent).not.toContain("GOAL_COMPLETE");
    expect(screen.getByTestId("session-goal-end")).toHaveTextContent(
      "Goal complete · ran 3h 41m over 2 turns",
    );
  });
});

describe("SessionGoalPopover end-goal actions", () => {
  const activeGoal: SessionGoal = {
    objective: "Convert the rest of the codebase to Rust",
    status: "active",
    at: "2026-12-14T15:52:10Z",
  };

  it("sends /goal clear for Codex and Cancel the goal. with pending copy for Antigravity", async () => {
    const onEndCodex = vi.fn().mockResolvedValue(undefined);
    const { rerender } = render(
      <SessionGoalPopover
        goal={activeGoal}
        sessionId="s-codex"
        provider="codex"
        nowMs={Date.parse("2026-12-14T17:04:10Z")}
        turns={14}
        onEndGoal={onEndCodex}
      />,
    );

    fireEvent.click(screen.getByTestId("session-header-goal-chip"));
    expect(screen.getByTestId("session-goal-progress")).toHaveTextContent("1h 12m · 14 turns");
    fireEvent.click(screen.getByTestId("session-goal-end-btn"));
    await waitFor(() => expect(onEndCodex).toHaveBeenCalledWith("/goal clear"));

    const onEndAgy = vi.fn().mockResolvedValue(undefined);
    rerender(
      <SessionGoalPopover
        goal={activeGoal}
        sessionId="s-agy"
        provider="antigravity"
        nowMs={Date.parse("2026-12-14T17:04:10Z")}
        turns={14}
        onEndGoal={onEndAgy}
      />,
    );

    fireEvent.click(screen.getByTestId("session-header-goal-chip"));
    fireEvent.click(screen.getByTestId("session-goal-end-btn"));
    await waitFor(() => expect(onEndAgy).toHaveBeenCalledWith("Cancel the goal."));
    expect(screen.getByTestId("session-goal-ending")).toHaveTextContent(
      "Asked Antigravity to end the goal · waiting for it to confirm",
    );
  });
});

describe("iOS transcript embed command chip and goal end divider", () => {
  it("renders command chip, tap-to-open receipt details, and goal end divider without leaking HTML comments", () => {
    const rows = presentTranscript({
      provider: "antigravity",
      items: [
        {
          kind: "event",
          session_id: "s-1",
          timestamp: "2026-12-14T15:52:10Z",
          event: userEvent({
            item: {
              command: {
                name: "goal",
                description: "Runs until the goal is complete.",
                recognized: true,
              },
            },
          }),
        },
        {
          kind: "event",
          session_id: "s-1",
          timestamp: "2026-12-14T16:14:10Z",
          event: assistantEvent({
            content_text: "Finished the conversion.\n\n<!-- GOAL_COMPLETE -->",
            timestamp: "2026-12-14T16:14:10Z",
            item: { goal_end: "complete" },
          }),
        },
      ],
    });

    expect(rows).toHaveLength(2);
    const userHtml = renderItem(rows[0], 0);
    expect(userHtml).toContain('class="cmd-chip"');
    expect(userHtml).toContain("/goal");
    expect(userHtml).toContain("✓ Antigravity ran /goal");
    expect(userHtml).toContain("Runs until the goal is complete.");

    const asstHtml = renderItem(rows[1], 1);
    expect(asstHtml).not.toContain("GOAL_COMPLETE");
    expect(asstHtml).toContain("Goal complete · ran 22m over 1 turn");
  });
});
