import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { AgentEvent } from "@/shared/api/agents";
import { MessageRow } from "../timeline/TimelineMessageRow";

const writeText = vi.fn();

beforeEach(() => {
  writeText.mockReset().mockResolvedValue(undefined);
  Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });
});
afterEach(() => vi.useRealTimers());

function row(event: Partial<AgentEvent>) {
  return render(
    <MessageRow
      event={{ id: 7, role: "assistant", content_text: "", timestamp: "2026-12-22T10:00:00Z", ...event } as AgentEvent}
      renderMedia={false}
      provider="claude"
    />,
  );
}

async function copy() {
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "Copy message" }));
  });
}

describe("copying a whole message", () => {
  it("copies a reply's Markdown source and says so", async () => {
    vi.useFakeTimers();
    const source = "## Done\n\n- **one**\n- `two`\n\n| a | b |\n| - | - |\n| 1 | 2 |";
    row({ content_text: source });
    await copy();
    expect(writeText).toHaveBeenCalledWith(source);
    expect(screen.getByText("Copied")).toBeInTheDocument();
    act(() => void vi.advanceTimersByTime(2000));
    expect(screen.queryByText("Copied")).toBeNull();
  });

  it("copies all of a message that shows only its start", async () => {
    const source = "line of text\n".repeat(120_000);
    row({ role: "user", content_text: source });
    expect(screen.getByRole("button", { name: "Show full message" })).toBeInTheDocument();
    await copy();
    expect(writeText).toHaveBeenCalledWith(source);
  });

  it("copies the words of an automated prompt without its envelope", async () => {
    row({ role: "user", content_text: '<automated source="ci">\nFix main\n</automated>' });
    await copy();
    expect(writeText).toHaveBeenCalledWith("Fix main");
  });

  it("has nothing to copy on an empty message or a reply still streaming", () => {
    row({ content_text: null });
    row({ id: -1, content_text: "Writ" });
    expect(screen.queryByRole("button", { name: "Copy message" })).toBeNull();
  });
});
