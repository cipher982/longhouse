import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import type { AgentEvent, AgentEventTurnEnd } from "@/shared/api/agents";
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

describe("System message seam and turn usage", () => {
  afterEach(() => {
    cleanup();
  });

  it("collapses Antigravity stop notices to one seam row and opens their raw envelopes", () => {
    render(<ProviderNoticeRow event={first} stream={[first, second]} isSelected={false} />);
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

  it("reads routine restart notices as background but keeps their raw text", () => {
    const routine = (event: AgentEvent): AgentEvent =>
      ({
        ...event,
        task_notification: { ...(event.task_notification as Record<string, unknown>), routine: true },
      }) as AgentEvent;
    render(<ProviderNoticeRow event={routine(first)} stream={[routine(first), routine(second)]} isSelected={false} />);
    const row = screen.getByTestId("session-system-notices");
    expect(row).toHaveAttribute("data-routine", "true");
    expect(row).toHaveClass("tl-system-notices--routine");
    expect(row).toHaveTextContent("2 notices · agy restarted between turns, nothing was running");
    expect(row).not.toHaveTextContent("user force cancellation");

    fireEvent.click(screen.getByRole("button", { name: /Expand system messages/ }));
    expect(screen.getAllByTestId("session-system-notice")).toHaveLength(2);
    expect(screen.getAllByTestId("session-system-notice-raw")[0].textContent).toContain("user force cancellation");
  });

  it("keeps a group loud when any notice in it is not routine", () => {
    const routineFirst = {
      ...first,
      task_notification: { ...(first.task_notification as Record<string, unknown>), routine: true },
    } as AgentEvent;
    render(<ProviderNoticeRow event={routineFirst} stream={[routineFirst, second]} isSelected={false} />);
    const row = screen.getByTestId("session-system-notices");
    expect(row).not.toHaveAttribute("data-routine");
    expect(row).toHaveTextContent("2 notices · user force cancellation, server restart");
  });

  it("opens the turn breakdown from the Turn finished footer", () => {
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

    render(<TurnEndRow turnEnd={turnEnd} />);
    expect(screen.queryByTestId("session-turn-usage-body")).toBeNull();
    const footer = screen.getByTestId("session-turn-usage");
    expect(footer).toHaveTextContent("Worked for 2s");
    expect(footer).toHaveAttribute("aria-expanded", "false");
    expect(footer).not.toHaveTextContent("5.5k");

    fireEvent.click(footer);
    expect(footer).toHaveAttribute("aria-expanded", "true");
    const body = screen.getByTestId("session-turn-usage-body");
    expect(body).toHaveTextContent("gemini-4-neon · xhigh");
    expect(body).toHaveTextContent("2 calls");
    expect(body).toHaveTextContent("5.5k new");
    expect(body).toHaveTextContent("384");
    expect(body).toHaveTextContent("$0.234");

    fireEvent.click(footer);
    expect(screen.queryByTestId("session-turn-usage-body")).toBeNull();
  });

  it("keeps a footer without usage as plain text", () => {
    render(
      <TurnEndRow
        turnEnd={{ duration_ms: 1200, ended_at: "2026-12-16T17:56:00Z", outcome: "completed" } as AgentEventTurnEnd}
      />,
    );
    expect(screen.getByTestId("session-turn-end")).toHaveTextContent("Worked for");
    expect(screen.queryByTestId("session-turn-usage")).toBeNull();
  });
});
