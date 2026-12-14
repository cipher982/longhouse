import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import type { SessionChecklist } from "@/shared/api/agents";
import { SessionGoalPopover, goalProgressLabel } from "../SessionGoalPopover";

const goal = {
  objective: "Rebuild and ship v2 of the report site.\nDone means all tests pass.",
  status: "active",
  at: "2026-12-04T01:05:06Z",
  tokens_used: 97_761,
  time_used_seconds: 948,
};

const activeChecklist: SessionChecklist = {
  items: [
    { id: "1", title: "Draft the plan", status: "completed" },
    { id: "2", title: "Build the site", status: "in_progress" },
    { id: "3", title: "Ship it", status: "pending" },
  ],
  counts: { total: 3, done: 1, in_progress: 1 },
  current_title: "Build the site",
  updated_at: "2026-12-04T01:05:06Z",
  provider_tool: "update_steps",
  state: "active",
};

describe("SessionGoalPopover", () => {
  it("shows the active goal chip with plan pips and opens the objective and plan", () => {
    render(
      <SessionGoalPopover
        goal={goal}
        checklist={activeChecklist}
        sessionId="goal-1"
        nowMs={Date.parse("2026-12-04T01:20:54Z")}
      />,
    );
    const chip = screen.getByTestId("session-header-goal-chip");
    expect(chip).toHaveAttribute("aria-expanded", "false");
    expect(chip).toHaveTextContent("Goal");
    expect(chip).toHaveTextContent("15m");
    expect(chip).toHaveTextContent("1/3");
    expect(screen.getByTestId("session-goal-plan-pips").querySelectorAll(".session-plan__seg")).toHaveLength(3);
    expect(screen.queryByTestId("session-goal-popover")).not.toBeInTheDocument();

    fireEvent.click(chip);
    expect(chip).toHaveAttribute("aria-expanded", "true");
    const popover = screen.getByTestId("session-goal-popover");
    expect(popover).toHaveTextContent("Goal");
    expect(screen.getByTestId("session-goal-progress")).toHaveTextContent("15m · 98k tokens");
    expect(screen.getByTestId("session-goal-objective")).toHaveTextContent("Done means all tests pass.");
    expect(popover).toHaveTextContent("1 of 3 done");
    expect(popover).toHaveTextContent("Build the site");
    expect(screen.getByTestId("session-goal-plan-list")).toHaveTextContent("Draft the plan");
    expect(screen.getByLabelText("Build the site, in progress")).toBeInTheDocument();

    fireEvent.keyDown(document, { key: "Escape" });
    expect(screen.queryByTestId("session-goal-popover")).not.toBeInTheDocument();
  });

  it("renders nothing without a goal", () => {
    const { container } = render(<SessionGoalPopover goal={null} sessionId="goal-2" />);
    expect(container).toBeEmptyDOMElement();
  });

  it("ends the goal from inside the popover and shows the provider's pending copy", async () => {
    const onEndGoal = vi.fn().mockResolvedValue(undefined);
    render(
      <SessionGoalPopover
        goal={goal}
        sessionId="goal-3"
        provider="codex"
        onEndGoal={onEndGoal}
      />,
    );
    fireEvent.click(screen.getByTestId("session-header-goal-chip"));
    fireEvent.click(screen.getByTestId("session-goal-end-btn"));
    await vi.waitFor(() => expect(onEndGoal).toHaveBeenCalledWith("/goal clear"));
  });

  it("names the token budget when one was set", () => {
    expect(goalProgressLabel({ ...goal, token_budget: 500_000 })).toBe("active · 15m · 98k tokens of 500k");
    expect(goalProgressLabel({ objective: "x", status: "budget_limited", at: goal.at })).toBe("budget limited");
  });
});
