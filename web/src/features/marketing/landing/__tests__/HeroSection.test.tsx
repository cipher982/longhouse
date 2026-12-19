import { fireEvent, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { HeroSection } from "../HeroSection";
import { trackAcquisitionEvent } from "../../analytics";

vi.mock("../../analytics", () => ({ trackAcquisitionEvent: vi.fn() }));
vi.mock("../Cabin", () => ({ Cabin: () => null }));

it("keeps the phone example separate from a real sandbox until the visitor opts in", () => {
  render(<><HeroSection /><details id="live-demo"><summary>Sandbox</summary></details></>);
  expect(screen.getByText("Scripted example")).toBeVisible();
  const sandbox = screen.getByText("Sandbox").closest("details")!;
  fireEvent.click(screen.getByRole("button", { name: "Add dark mode" }));
  expect(screen.getByText(/theme.css updated/)).toBeVisible();
  fireEvent.click(screen.getByRole("button", { name: "Replay example" }));
  expect(screen.getByRole("button", { name: "Add dark mode" })).toBeVisible();
  expect(sandbox.open).toBe(false);
  expect(trackAcquisitionEvent).toHaveBeenCalledExactlyOnceWith("preview_send");
  fireEvent.click(screen.getByRole("link", { name: /real Claude Code/ }));
  expect(sandbox.open).toBe(true);
});
