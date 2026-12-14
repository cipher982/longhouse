import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { SampleArchive } from "../SampleArchive";
import { trackAcquisitionEvent } from "../../analytics";

vi.mock("../../analytics", () => ({ trackAcquisitionEvent: vi.fn() }));

describe("Sample archive", () => {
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
    render(<SampleArchive />);
    fireEvent.click(screen.getByText("Fix the cart cache key"));
    expect(screen.getByRole("article")).toHaveTextContent("Read only");
    expect(screen.getByText(/Longhouse imported this OpenCode session/)).toBeVisible();
    const button = screen.getByRole("button", { name: "timeout" });
    fireEvent.click(button);
    expect(screen.getByRole("article")).toHaveTextContent("longhouse codex");
    expect(screen.getByText(/while it runs on devbox/)).toBeVisible();
    expect(screen.getByRole("article")).toHaveTextContent("Managed");
    fireEvent.click(button);
    expect(screen.getByRole("status")).toHaveTextContent("4 matching sessions");
  });
});
