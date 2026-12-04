import { fireEvent, render, screen, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import type { AgentEvent } from "@/shared/api/agents";
import { ProviderNoticeRow } from "../ProviderNoticeRow";

const H100 = "[colab_lane] GPU H100 unavailable (rc=1); trying next candidate...";

function tick(id: number, minute: number, text: string): AgentEvent {
  return {
    id,
    role: "system",
    interaction_kind: "provider_notification",
    timestamp: `2026-12-04T17:${minute}:00Z`,
    content_text: 'Monitor event: "lane.py alpasim pilot progress"',
    tool_input_json: null,
    tool_output_text: null,
    tool_call_id: null,
    task_notification: {
      task_id: "bhpflwe8p",
      summary: 'Monitor event: "lane.py alpasim pilot progress"',
      source: "queue_operation",
      stream_kind: "monitor",
      stream_label: "lane.py alpasim pilot progress",
      event: text,
    },
  } as unknown as AgentEvent;
}

const stream = [
  tick(1, 48, H100),
  tick(2, 48, H100),
  tick(3, 49, "Traceback (most recent call last)\nColabRequestError: Failed to issue request POST"),
  tick(4, 52, H100),
];

describe("TaskStreamRow", () => {
  it("is one row: kind, name, count and the newest line", () => {
    render(<ProviderNoticeRow event={stream[0]} stream={stream} isSelected={false} />);
    const row = screen.getByTestId("session-task-stream");
    expect(row.id).toBe("event-1");
    expect(within(row).getByText("Monitor")).toBeTruthy();
    expect(within(row).getByText("lane.py alpasim pilot progress")).toBeTruthy();
    expect(within(row).getByText("4 events")).toBeTruthy();
    expect(screen.getByTestId("session-task-stream-latest").textContent).toBe(H100);
    expect(screen.queryByTestId("session-task-stream-events")).toBeNull();
  });

  it("opens to every event, repeats counted, a traceback behind its own tap", () => {
    render(<ProviderNoticeRow event={stream[0]} stream={stream} isSelected={false} />);
    fireEvent.click(screen.getByRole("button", { name: /Expand lane.py alpasim pilot progress/ }));
    const events = screen.getByTestId("session-task-stream-events");
    expect(within(events).getAllByRole("listitem")).toHaveLength(3);
    expect(within(events).getByText("×2")).toBeTruthy();
    const traceback = within(events).getByRole("button", { name: "ColabRequestError: Failed to issue request POST" });
    expect(within(events).queryByText(/Traceback \(most recent call last\)/)).toBeNull();
    fireEvent.click(traceback);
    expect(within(events).getByText(/Traceback \(most recent call last\)/)).toBeTruthy();
  });

  it("opens when a link selects one of its events", () => {
    const { rerender } = render(<ProviderNoticeRow event={stream[0]} stream={stream} isSelected={false} />);
    expect(screen.queryByTestId("session-task-stream-events")).toBeNull();
    rerender(<ProviderNoticeRow event={stream[0]} stream={stream} isSelected />);
    expect(screen.getByTestId("session-task-stream-events")).toBeTruthy();
  });

  it("an opened notice stays open when its task's next event arrives", () => {
    const { rerender } = render(<ProviderNoticeRow event={stream[0]} isSelected={false} />);
    fireEvent.click(screen.getByRole("button", { name: /Expand/ }));
    rerender(<ProviderNoticeRow event={stream[0]} stream={stream.slice(0, 2)} isSelected={false} />);
    expect(screen.getByTestId("session-task-stream-events")).toBeTruthy();
  });

  it("a single notice keeps the plain row, its event behind a tap", () => {
    render(<ProviderNoticeRow event={stream[0]} isSelected={false} />);
    expect(screen.queryByTestId("session-task-stream")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /Expand/ }));
    expect(screen.getByTestId("session-task-notification-result").textContent).toBe(H100);
  });
});
