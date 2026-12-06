import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.unmock("../auth");

const health = vi.hoisted(() => ({ status: "available" as "available" | "unavailable" | "checking" }));

vi.mock("../useServiceHealth", () => ({
  isServiceUnavailable: (error: unknown) => Boolean(error && typeof error === "object" && "status" in error),
  useServiceHealth: () => ({ status: health.status, retryCount: 2, retry: vi.fn() }),
}));
vi.mock("@/shared/lib/config", async (importOriginal) => {
  const original = await importOriginal<{ default: object; config: object }>();
  const patched = { ...original.config, authEnabled: true, demoMode: false };
  return { ...original, default: patched, config: patched };
});

import { AuthGuard, AuthProvider } from "../auth";

const USER = { id: 1, email: "user@example.com", is_active: true, created_at: new Date(0).toISOString() };

function renderGuard() {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter>
        <AuthProvider>
          <AuthGuard>
            <div>the timeline</div>
          </AuthGuard>
        </AuthProvider>
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

describe("AuthGuard through a restart", () => {
  beforeEach(() => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response(JSON.stringify({ authenticated: true, user: USER }), { status: 200 })),
    );
  });
  afterEach(() => vi.unstubAllGlobals());

  it("keeps the app for a signed-in user and shows a banner when the health check fails", async () => {
    health.status = "unavailable";
    renderGuard();
    expect(await screen.findByText("the timeline")).toBeInTheDocument();
    expect(screen.getByTestId("service-reconnecting")).toHaveTextContent("Longhouse is restarting");
  });

  it("shows the full-screen waiting page when nobody is signed in yet", async () => {
    health.status = "unavailable";
    vi.stubGlobal("fetch", vi.fn(async () => new Response("{}", { status: 503 })));
    renderGuard();
    await waitFor(() => expect(screen.queryByText("the timeline")).not.toBeInTheDocument());
    expect(screen.queryByTestId("service-reconnecting")).not.toBeInTheDocument();
  });
});
