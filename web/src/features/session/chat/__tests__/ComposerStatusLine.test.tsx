import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { ComposerStatusLine } from "../ComposerStatusLine";
import type { SessionChatTarget } from "../SessionChat";

const session = {
  id: "sess-starting",
  provider: "omp",
  device_id: "cube",
  session_state: {},
  pending_background_agent_count: 0,
} as unknown as SessionChatTarget;

function renderLine(startingLabel: string | null, tone: "cool" | "attention" = "cool") {
  return render(
    <ComposerStatusLine
      session={session}
      activityNowMs={Date.now()}
      accessoryInToolbar
      showComposerUnavailableState={false}
      showMachineChip={false}
      isMobileComposer={false}
      parkedBackgroundWork={false}
      isInterrupting={false}
      stopInterruptButton={null}
      composerState={{ tone, text: tone === "attention" ? "Needs an answer" : "Idle since 9:21" } as never}
      isDelegatedWork={false}
      executing={false}
      runningRow={null}
      runningCallCount={0}
      streamAhead={false}
      composerElapsedSeconds={null}
      composerLeadLabel={null}
      composerObservedClock={null}
      startingLabel={startingLabel}
    />,
  );
}

describe("ComposerStatusLine provider start", () => {
  it("says the provider is starting in place of the resting line", () => {
    renderLine("Starting OMP on cube");
    expect(screen.getByTestId("session-status-starting")).toHaveTextContent("Starting OMP on cube");
    expect(screen.getByTestId("session-status-now")).toHaveAttribute("data-now", "starting");
    expect(screen.queryByText("Idle since 9:21")).toBeNull();
  });

  it("rests when nothing is starting, and a question still wins", () => {
    renderLine(null);
    expect(screen.queryByTestId("session-status-starting")).toBeNull();
    expect(screen.getByText("Idle since 9:21")).toBeInTheDocument();

    renderLine("Starting OMP on cube", "attention");
    expect(screen.getByTestId("session-status-needs-you")).toBeInTheDocument();
  });
});
