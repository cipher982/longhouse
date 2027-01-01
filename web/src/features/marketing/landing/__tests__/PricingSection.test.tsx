import { render, screen, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { PricingSection } from "../PricingSection";

vi.mock("../../analytics", () => ({
  trackAcquisitionEvent: vi.fn(),
}));

function card(name: string) {
  const heading = screen.getByRole("heading", { name });
  return within(heading.closest(".landing-pricing-card") as HTMLElement);
}

describe("PricingSection", () => {
  it("sends hosted to signup and self-hosted to the server guide, as links that work before hydration", () => {
    render(<PricingSection />);

    expect(card("Hosted").getByRole("link", { name: "Join the free beta" })).toHaveAttribute(
      "href",
      "https://longhouse.ai/signup",
    );
    expect(card("Hosted").getByText(/\$20\/month/)).toBeInTheDocument();
    expect(card("Hosted").getByRole("link", { name: "Plan and billing" })).toHaveAttribute(
      "href",
      "https://longhouse.ai/dashboard?manage=1",
    );
    expect(card("Hosted").getByText(/costs \$20 a month and renews monthly/)).toBeInTheDocument();
    expect(card("Hosted").getByText(/Beta testers pay nothing while seats last/)).toHaveTextContent(
      "Enter code LONGHOUSEBETA at checkout and you won’t be charged or asked for a card.",
    );
    expect(card("Hosted").queryByText(/alpha|switch to paid/i)).not.toBeInTheDocument();
    expect(card("Hosted").getByText(/access ends after the paid month/)).toBeInTheDocument();
    expect(card("Hosted").getByText(/6.25 GiB of storage/)).toBeInTheDocument();
    // The Mac app is a client; it cannot run the server the Self-Hosted card sells.
    const selfHost = card("Self-Hosted");
    expect(selfHost.getByText("Free")).toBeInTheDocument();
    expect(selfHost.getByRole("link", { name: "Read the self-host guide" })).toHaveAttribute("href", "/docs/quickstart#self-host");
    expect(selfHost.getByRole("link", { name: "Try a sample search in the terminal" })).toHaveAttribute(
      "href",
      "/docs/quickstart#terminal-demo",
    );
    expect(selfHost.queryByRole("link", { name: /Mac app/ })).not.toBeInTheDocument();
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
  });
});
