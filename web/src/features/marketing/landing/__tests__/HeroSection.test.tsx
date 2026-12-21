import { fireEvent, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { HeroSection } from "../HeroSection";
import { MachineSurfaceSection } from "../MachineSurfaceSection";
import { trackAcquisitionEvent } from "../../analytics";

vi.mock("../../analytics", () => ({ trackAcquisitionEvent: vi.fn() }));
vi.mock("../Cabin", () => ({ Cabin: () => null }));

it("shows the name, the cross-agent archive and the phone workflow before setup", () => {
  render(<HeroSection />);
  expect(screen.getByRole("heading", { name: "Longhouse" })).toBeVisible();
  expect(screen.getByText(/Search your coding sessions across agents and computers/)).toBeVisible();
  expect(screen.getByRole("link", { name: "How it works" })).toHaveAttribute("href", "#execution");
  const agents = screen.getByRole("link", { name: "Compare supported agents" });
  expect(agents).toHaveAttribute("href", "#providers");
  for (const name of ["Claude Code", "Codex", "Cursor", "OpenCode", "Pi", "Oh My Pi", "Antigravity", "Grok Build"]) {
    expect(agents).toHaveTextContent(name);
  }
});

it("keeps the sandbox closed when following the setup link", () => {
  render(<><HeroSection /><MachineSurfaceSection /><details id="live-demo"><summary>Sandbox</summary></details></>);
  const sandbox = screen.getByText("Sandbox").closest("details")!;
  fireEvent.click(screen.getByRole("link", { name: "How it works" }));
  expect(sandbox.open).toBe(false);
  expect(trackAcquisitionEvent).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("link", { name: /Try live demo/ }));
  expect(sandbox.open).toBe(true);
});
