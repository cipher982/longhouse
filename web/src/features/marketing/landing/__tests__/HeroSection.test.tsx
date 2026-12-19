import { fireEvent, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { HeroSection } from "../HeroSection";
import { trackAcquisitionEvent } from "../../analytics";

vi.mock("../../analytics", () => ({ trackAcquisitionEvent: vi.fn() }));
vi.mock("../Cabin", () => ({ Cabin: () => null }));

it("explains the phone workflow and opens the sandbox only on request", () => {
  render(<><HeroSection /><details id="live-demo"><summary>Sandbox</summary></details></>);
  expect(screen.getByRole("heading", { name: "Run coding agents from your phone." })).toBeVisible();
  expect(screen.getByText(/Claude Code and Codex on your computer/)).toBeVisible();
  expect(screen.getByRole("link", { name: "Compare supported agents" })).toHaveAttribute("href", "#providers");
  const sandbox = screen.getByText("Sandbox").closest("details")!;
  expect(sandbox.open).toBe(false);
  expect(trackAcquisitionEvent).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("link", { name: /Try live demo/ }));
  expect(sandbox.open).toBe(true);
});
