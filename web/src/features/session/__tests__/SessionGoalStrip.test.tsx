import { describe, expect, it } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { SessionGoalStrip, goalProgressLabel } from "../SessionGoalStrip";

const goal = {
  objective: "Rebuild and ship v2 of the report site.\nDone means all tests pass.",
  status: "active",
  at: "2026-12-04T01:05:06Z",
  tokens_used: 97_761,
  time_used_seconds: 948,
};

describe("SessionGoalStrip", () => {
  it("shows the goal on one line and the whole objective when opened", () => {
    render(<SessionGoalStrip goal={goal} sessionId="goal-1" />);
    const toggle = screen.getByTestId("session-goal-toggle");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(toggle).toHaveTextContent("Goal");
    expect(screen.getByTestId("session-goal-progress")).toHaveTextContent("active · 15m · 98k tokens");
    expect(screen.queryByTestId("session-goal-objective")).not.toBeInTheDocument();

    fireEvent.click(toggle);
    expect(screen.getByTestId("session-goal-objective")).toHaveTextContent("Done means all tests pass.");
  });

  it("renders nothing without a goal", () => {
    const { container } = render(<SessionGoalStrip goal={null} sessionId="goal-2" />);
    expect(container).toBeEmptyDOMElement();
  });

  it("names the token budget when one was set", () => {
    expect(goalProgressLabel({ ...goal, token_budget: 500_000 })).toBe("active · 15m · 98k tokens of 500k");
    expect(goalProgressLabel({ objective: "x", status: "budget_limited", at: goal.at })).toBe("budget limited");
  });
});
