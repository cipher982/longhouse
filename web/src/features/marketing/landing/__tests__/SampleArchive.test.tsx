import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { SampleArchive } from "../SampleArchive";
import { trackAcquisitionEvent } from "../../analytics";

vi.mock("../../analytics", () => ({ trackAcquisitionEvent: vi.fn() }));

describe("Sample archive", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.clearAllMocks();
  });

  it.each(["pause", "blur", "Enter"])("counts the first typed match once on %s without the query", (trigger) => {
    vi.useFakeTimers();
    render(<SampleArchive />);
    const input = screen.getByRole("searchbox");
    fireEvent.change(input, { target: { value: "cart" } });
    act(() => vi.advanceTimersByTime(300));
    fireEvent.change(input, { target: { value: "cartoon" } });
    act(() => vi.advanceTimersByTime(500));
    expect(trackAcquisitionEvent).not.toHaveBeenCalled();
    fireEvent.change(input, { target: { value: "checkout" } });
    if (trigger === "pause") act(() => vi.advanceTimersByTime(500));
    else if (trigger === "blur") fireEvent.blur(input);
    else fireEvent.keyDown(input, { key: "Enter" });
    expect(trackAcquisitionEvent).toHaveBeenCalledWith("sample_typed_match");
    fireEvent.change(input, { target: { value: "timeout" } });
    fireEvent.blur(input);
    act(() => vi.advanceTimersByTime(500));
    expect(trackAcquisitionEvent).toHaveBeenCalledTimes(1);
  });

  it("searches local examples by device and code without logging visitor text", () => {
    render(<SampleArchive />);
    const input = screen.getByRole("searchbox");
    fireEvent.change(input, { target: { value: "MACBOOK cart.ts [storeId" } });
    expect(screen.getByRole("article")).toHaveTextContent("Read only");
    expect(screen.getByRole("status")).toHaveTextContent("1 matching session");
    fireEvent.change(input, { target: { value: "private example" } });
    expect(screen.queryByRole("article")).toBeNull();
    fireEvent.click(screen.getByText("Clear search"));
    expect(input).toHaveValue("");
    expect(trackAcquisitionEvent).not.toHaveBeenCalled();
  });

  it("switches between imported and managed examples and clears a repeated suggestion", () => {
    vi.useFakeTimers();
    render(<SampleArchive />);
    fireEvent.click(screen.getByText("Fix the cart cache key"));
    expect(screen.getByRole("article")).toHaveTextContent("Read only");
    expect(screen.getByText(/Longhouse imported this OpenCode session/)).toBeVisible();
    const button = screen.getByRole("button", { name: "timeout" });
    fireEvent.click(button);
    expect(screen.getByRole("article")).toHaveTextContent("longhouse codex");
    expect(screen.getByText(/while it runs on devbox/)).toBeVisible();
    expect(screen.getByRole("article")).toHaveTextContent("Managed");
    act(() => vi.advanceTimersByTime(500));
    fireEvent.click(button);
    expect(screen.getByRole("status")).toHaveTextContent("4 matching sessions");
    expect(trackAcquisitionEvent).toHaveBeenCalledTimes(2);
    expect(trackAcquisitionEvent).toHaveBeenLastCalledWith("sample_search", { example: "timeout" });
  });
});
