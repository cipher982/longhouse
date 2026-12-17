import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter, Route, Routes } from "react-router";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.unmock("../auth");

vi.mock("@/shared/lib/config", async (importOriginal) => {
  const original = await importOriginal<{ config: object }>();
  const patched = { ...original.config, authEnabled: true, demoMode: false };
  return { ...original, config: patched };
});

import { AuthGuard, AuthProvider } from "../auth";

const USER = { id: 1, email: "user@example.com", is_active: true, created_at: new Date(0).toISOString() };

function status(body: unknown, init: ResponseInit = { status: 200 }) {
  return new Response(JSON.stringify(body), init);
}

function renderGuard() {
  const queryClient = new QueryClient();
  render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter initialEntries={["/timeline"]}>
        <Routes>
          <Route path="/login" element={<div>the login page</div>} />
          <Route
            path="*"
            element={
              <AuthProvider>
                <AuthGuard>
                  <div>the timeline</div>
                </AuthGuard>
              </AuthProvider>
            }
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

function urls(fetchMock: ReturnType<typeof vi.fn>): string[] {
  return fetchMock.mock.calls.map((call) => String(call[0]));
}

describe("AuthGuard", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("renders the app when /auth/status says signed in", async () => {
    const fetchMock = vi.fn(async () => status({ authenticated: true, user: USER }));
    vi.stubGlobal("fetch", fetchMock);
    renderGuard();
    expect(await screen.findByText("the timeline")).toBeInTheDocument();
    expect(urls(fetchMock)).toEqual([expect.stringContaining("/auth/status")]);
  });

  it("goes to sign in when signed out, with no refresh call", async () => {
    const fetchMock = vi.fn(async () => status({ authenticated: false, user: null }));
    vi.stubGlobal("fetch", fetchMock);
    renderGuard();
    expect(await screen.findByText("the login page")).toBeInTheDocument();
    expect(urls(fetchMock).some((url) => url.includes("refresh"))).toBe(false);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("retries once, then shows the status and code with a Retry button", async () => {
    const fetchMock = vi.fn(async () => status({ detail: { code: "catalog_unavailable" } }, { status: 503 }));
    vi.stubGlobal("fetch", fetchMock);
    renderGuard();
    expect(await screen.findByText("HTTP 503 (catalog_unavailable)", {}, { timeout: 4000 })).toBeInTheDocument();
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(screen.queryByText("the timeline")).not.toBeInTheDocument();

    fetchMock.mockImplementation(async () => status({ authenticated: true, user: USER }));
    await userEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText("the timeline")).toBeInTheDocument();
  });

  it("does not retry a 4xx answer", async () => {
    const fetchMock = vi.fn(async () => new Response("nope", { status: 403 }));
    vi.stubGlobal("fetch", fetchMock);
    renderGuard();
    expect(await screen.findByText("HTTP 403")).toBeInTheDocument();
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });
});
