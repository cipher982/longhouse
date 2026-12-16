import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type { AgentEvent, AgentEventTurnEnd } from "@/shared/api/agents";
import { DetailsModeProvider, DetailsSwitch } from "../detailsMode";
import { ProviderNoticeRow } from "../ProviderNoticeRow";
import { TurnEndRow } from "../timeline/TimelineStructuralRows";
import { formatTime } from "@/shared/session/model";

function stoppedNotice(id: number, reason: string, noticedAt: string): AgentEvent {
  return {
    id,
    role: "system",
    interaction_kind: "provider_notification",
    timestamp: "2026-12-16T17:55:43Z",
    content_text:
      `The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n` +
      `<SYSTEM_MESSAGE>\n[Message] timestamp=${noticedAt} sender=system priority=MESSAGE_PRIORITY_LOW content=[Notice] All your subagents and background tasks have been stopped due to ${reason}.\n</SYSTEM_MESSAGE>`,
    tool_input_json: null,
    tool_output_text: null,
    tool_call_id: null,
    task_notification: {
      task_id: "*",
      status: "cancelled",
      source: "antigravity_all_tasks_stopped",
      reason,
      noticed_at: noticedAt,
    },
  } as unknown as AgentEvent;
}

const first = stoppedNotice(1, "user force cancellation", "2026-12-16T17:44:10Z");
const second = stoppedNotice(2, "server restart", "2026-12-16T17:55:42Z");

describe("Details mode and system message seam", () => {
  beforeEach(() => {
    window.localStorage.clear();
  });
  afterEach(() => {
    cleanup();
    window.localStorage.clear();
  });

  it("collapses Antigravity stop notices to one seam row and opens their raw envelopes", () => {
    render(
      <DetailsModeProvider>
        <ProviderNoticeRow event={first} stream={[first, second]} isSelected={false} />
      </DetailsModeProvider>,
    );
    const row = screen.getByTestId("session-system-notices");
    expect(row).toHaveTextContent("System messages");
    expect(row).toHaveTextContent("2 notices · user force cancellation, server restart");
    expect(screen.queryByTestId("session-system-notice")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /Expand system messages/ }));
    const notices = screen.getAllByTestId("session-system-notice");
    expect(notices).toHaveLength(2);
    expect(notices[0]).toHaveTextContent(`dated ${formatTime("2026-12-16T17:44:10Z")}`);
    expect(notices[0]).toHaveTextContent("user force cancellation");
    expect(screen.getAllByTestId("session-system-notice-raw")[0].textContent).toContain("<SYSTEM_MESSAGE>");
    expect(screen.getAllByTestId("session-system-notice-fact")[0].textContent).toContain(
      '"source":"antigravity_all_tasks_stopped"',
    );
  });

  it("turns usage on from the header switch and expands the turn breakdown", () => {
    const turnEnd = {
      duration_ms: 2600,
      ended_at: "2026-12-16T17:56:00Z",
      outcome: "completed",
      usage: {
        input_tokens: 5510,
        output_tokens: 384,
        cache_read_input_tokens: 418550,
        cache_creation_input_tokens: 0,
        thinking_tokens: 120,
        context_tokens: 424060,
        context_window: 1000000,
        model: "gemini-4-neon",
        effort: "xhigh",
        calls: 2,
        cost_usd: 0.234,
      },
    } as AgentEventTurnEnd;

    render(
      <DetailsModeProvider>
        <DetailsSwitch />
        <TurnEndRow turnEnd={turnEnd} />
      </DetailsModeProvider>,
    );
    expect(screen.queryByTestId("session-turn-usage")).toBeNull();
    const toggle = screen.getByTestId("session-details-switch");
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-checked", "true");
    expect(window.localStorage.getItem("longhouse.details.enabled")).toBe("1");

    const usage = screen.getByTestId("session-turn-usage");
    expect(usage).toHaveTextContent("5.5k new in");
    expect(usage).toHaveTextContent("cached");
    expect(usage).toHaveTextContent("384 out");
    expect(usage).toHaveTextContent("$0.234");
    fireEvent.click(usage);
    expect(screen.getByTestId("session-turn-usage-body")).toHaveTextContent("Model");
    expect(screen.getByTestId("session-turn-usage-body")).toHaveTextContent("gemini-4-neon · xhigh");
    expect(screen.getByTestId("session-turn-usage-body")).toHaveTextContent("2 calls");
  });

  it("remembers Details mode across mounts", () => {
    window.localStorage.setItem("longhouse.details.enabled", "1");
    render(
      <DetailsModeProvider>
        <DetailsSwitch />
      </DetailsModeProvider>,
    );
    expect(screen.getByTestId("session-details-switch")).toHaveAttribute("aria-checked", "true");
  });
});
