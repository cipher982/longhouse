import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import type { TimelineSessionCard } from "@/shared/api/agents";
import { makeSessionStateFacts, mirrorServedSignal } from "@/shared/test/sessionState";
import { SessionRow } from "../SessionRow";

function card(sessionState: ReturnType<typeof makeSessionStateFacts>): TimelineSessionCard {
  return {
    thread_id: "thread-1",
    head: {
      id: "sess-1",
      provider: "claude",
      project: "zerg",
      device_id: "cinder",
      git_branch: "main",
      started_at: "2026-05-19T15:00:00Z",
      last_activity_at: "2026-05-19T15:59:00Z",
      timeline_title: "Port the fire into timeline rows",
      session_state: sessionState,
    },
  } as unknown as TimelineSessionCard;
}

function renderRow(thread: TimelineSessionCard) {
  const queryClient = new QueryClient();
  return render(
    <QueryClientProvider client={queryClient}>
      <SessionRow thread={thread} onClick={() => {}} relativeNowMs={Date.parse("2026-05-19T16:00:00Z")} />
    </QueryClientProvider>,
  );
}

describe("SessionRow status label", () => {
  it("shows the server's primary label verbatim", () => {
    const facts = makeSessionStateFacts({ activity: "thinking", tool: "Bash", observedAt: "2026-05-19T15:59:00Z" });
    renderRow(card(facts));
    const activity = screen.getByTestId("session-row").querySelector(".inbox-row-activity");
    expect(activity).toHaveTextContent("Thinking");
    expect(activity).not.toHaveTextContent("Bash");
    expect(activity).not.toHaveTextContent("Working");
  });

  it("shows the server's words for a tool it is running", () => {
    const facts = makeSessionStateFacts({ activity: "executing", observedAt: "2026-05-19T15:59:00Z" });
    renderRow(card(facts));
    expect(screen.getByTestId("session-row").querySelector(".inbox-row-activity")).toHaveTextContent("Using Shell");
  });

  it("demotes an expired work claim instead of repeating the served label", () => {
    const facts = makeSessionStateFacts({
      activity: "executing",
      observedAt: "2026-05-19T15:40:00Z",
      activityValidUntil: "2026-05-19T15:45:00Z",
    });
    renderRow(card(facts));
    const row = screen.getByTestId("session-row");
    const activity = row.querySelector(".inbox-row-activity");
    expect(activity).toHaveTextContent("Activity uncertain");
    expect(activity).not.toHaveTextContent("Using Shell");
    expect(row).toHaveAttribute("data-status", "unknown");
    expect(activity).toHaveAttribute("data-signal", "unknown");
  });


  it("preserves a failed-run label when old activity evidence expires", () => {
    const facts = makeSessionStateFacts({
      activity: "blocked",
      workingSet: "open",
      activityValidUntil: "2026-05-19T15:45:00Z",
    });
    facts.run = { lifecycle: "ended", end_reason: "run_failed" };
    facts.presentation.primary = {
      key: "ended",
      label: "Run failed",
      tone: "blocked",
      observed_at: "2026-05-19T15:40:00Z",
    };
    facts.presentation.signal = mirrorServedSignal(facts.presentation.primary, {
      activity: { state: "blocked", valid_until: "2026-05-19T15:45:00Z" },
    });
    renderRow(card(facts));

    const row = screen.getByTestId("session-row");
    const activity = row.querySelector(".inbox-row-activity");
    expect(activity).toHaveTextContent("Run failed");
    expect(activity).not.toHaveTextContent("Activity uncertain");
    expect(activity).toHaveAttribute("data-signal", "attention");
  });
  it("keeps the served label while the claim is still fresh", () => {
    const facts = makeSessionStateFacts({
      activity: "executing",
      observedAt: "2026-05-19T15:59:00Z",
      activityValidUntil: "2026-05-19T16:05:00Z",
    });
    renderRow(card(facts));
    expect(screen.getByTestId("session-row").querySelector(".inbox-row-activity")).toHaveTextContent("Using Shell");
  });

  it("renders an exited Helm run as a closed-signal receded row while keeping open disposition", () => {
    const facts = makeSessionStateFacts({
      activity: "quiescent",
      mode: "helm",
    });
    facts.run = { lifecycle: "ended" };
    facts.presentation.primary = {
      key: "ended",
      label: "Ended",
      tone: "closed",
      observed_at: "2026-05-19T15:50:00Z",
    };
    facts.presentation.signal = mirrorServedSignal(facts.presentation.primary, {
      activity: { state: "quiescent", valid_until: null },
    });
    renderRow(card(facts));

    const row = screen.getByTestId("session-row");
    const activity = row.querySelector(".inbox-row-activity");
    expect(facts.disposition.state).toBe("open");
    expect(activity).toHaveTextContent("Ended");
    expect(activity).toHaveAttribute("data-signal", "closed");
    expect(row).toHaveAttribute("data-closed", "true");
  });

  it("keeps a history failed run quiet and static while preserving its label", () => {
    const facts = makeSessionStateFacts({ activity: "quiescent", workingSet: "history" });
    facts.run = { lifecycle: "ended", end_reason: "provider_quota_exceeded" };
    facts.presentation.primary = {
      key: "provider_error",
      label: "Usage limit reached",
      tone: "blocked",
      observed_at: "2026-05-19T15:00:00Z",
    };
    facts.presentation.signal = mirrorServedSignal(facts.presentation.primary, {
      workingSet: facts.working_set,
    });
    renderRow(card(facts));

    const row = screen.getByTestId("session-row");
    const activity = row.querySelector(".inbox-row-activity");
    expect(activity).toHaveTextContent("Usage limit reached");
    expect(activity).toHaveAttribute("data-signal", "quiet");
    expect(row.querySelector(".hearth-lamp")).toHaveAttribute("data-mode", "idle");
    expect(row.querySelector(".hearth-lamp__cell")).toHaveAttribute("data-hearth", "glyph");
  });

  it("renders a history row at rest even if its served signal still says working", () => {
    const facts = makeSessionStateFacts({
      activity: "executing",
      tool: "Bash",
      observedAt: "2026-05-19T15:59:00Z",
      activityValidUntil: "2026-05-19T16:05:00Z",
      workingSet: "history",
    });
    facts.presentation.signal = { state: "working", valid_until: "2026-05-19T16:05:00Z" };
    expect(facts.presentation.signal?.state).toBe("working");
    renderRow(card(facts));

    const row = screen.getByTestId("session-row");
    expect(row.querySelector(".inbox-row-activity")).toHaveAttribute("data-signal", "working");
    expect(row.querySelector(".hearth-lamp")).toHaveAttribute("data-mode", "idle");
    expect(row.querySelector(".hearth-lamp__cell")).toHaveAttribute("data-hearth", "glyph");
  });

  it("renders passive background shell as quiet signal with Background label until delegation window expires", () => {
    const facts = makeSessionStateFacts({
      activity: "quiescent",
      observedAt: "2026-05-19T15:59:00Z",
      activityValidUntil: "2026-05-19T16:05:00Z",
    });
    facts.delegation = {
      state: "pending",
      count: 1,
      kinds: { shell: 1 },
      observed_at: "2026-05-19T15:59:00Z",
      valid_until: "2026-05-19T16:10:00Z",
      items: [
        {
          id: "shell-1",
          kind: "shell",
          status: "running",
          description: "Wait on QA",
          first_observed_at: "2026-05-19T15:59:00Z",
        },
      ],
    };
    facts.presentation.primary = {
      key: "delegated_work",
      label: "Background · 1 command",
      tone: "idle",
      observed_at: "2026-05-19T15:59:00Z",
    };
    facts.presentation.signal = mirrorServedSignal(facts.presentation.primary, {
      delegation: facts.delegation,
    });
    renderRow(card(facts));

    const row = screen.getByTestId("session-row");
    const activity = row.querySelector(".inbox-row-activity");
    expect(activity).toHaveTextContent("Background · 1 command");
    expect(activity).toHaveAttribute("data-signal", "quiet");
  });
});
