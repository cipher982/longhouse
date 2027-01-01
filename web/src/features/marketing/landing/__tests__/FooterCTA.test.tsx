import { render, screen } from "@testing-library/react";
import { MemoryRouter, matchRoutes } from "react-router";
import { describe, expect, it, vi } from "vitest";
import { FooterCTA } from "../FooterCTA";

vi.mock("../../analytics", () => ({
  trackAcquisitionEvent: vi.fn(),
}));

function renderFooter() {
  return render(
    <MemoryRouter>
      <FooterCTA />
    </MemoryRouter>
  );
}

describe("FooterCTA", () => {
  it("renders its calls to action as links, so they work before the page hydrates", () => {
    renderFooter();

    expect(screen.getByRole("link", { name: "Join the free beta" })).toHaveAttribute("href", "https://longhouse.ai/signup");
    expect(screen.getByRole("link", { name: "Self-host guide" })).toHaveAttribute("href", "/docs/quickstart#self-host");
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
  });

  it("links the legal pages users are told to read", () => {
    renderFooter();

    const nav = screen.getByRole("navigation", { name: "Footer" });
    const hrefs = Array.from(nav.querySelectorAll("a")).map((a) => a.getAttribute("href"));

    // Privacy, Security, and Terms cross-reference each other in their copy; a
    // page reachable only by typing the URL is not actually published. Privacy
    // and Terms are the control plane's pages on longhouse.ai.
    expect(hrefs).toContain("https://longhouse.ai/privacy");
    expect(hrefs).toContain("/security");
    expect(hrefs).toContain("https://longhouse.ai/terms");
  });

  it(
    "keeps every internal footer link resolvable in the router",
    async () => {
      const { buildAppRoutes } = await import("@/app/App");
      renderFooter();

      const nav = screen.getByRole("navigation", { name: "Footer" });
      const internal = Array.from(nav.querySelectorAll("a"))
        .map((a) => a.getAttribute("href") ?? "")
        .filter((href) => href.startsWith("/"));

      expect(internal.length).toBeGreaterThan(0);

      for (const demoMode of [false, true]) {
        for (const href of internal) {
          const matches = matchRoutes(buildAppRoutes({ demoMode, singleTenant: false }), href);
          const leafPath = matches?.at(-1)?.route.path;

          expect(matches, `Expected ${href} to resolve (demoMode=${demoMode})`).not.toBeNull();
          expect(
            leafPath,
            `Expected ${href} to avoid the wildcard fallback (demoMode=${demoMode})`
          ).not.toBe("*");
        }
      }
    },
    15_000
  );
});
