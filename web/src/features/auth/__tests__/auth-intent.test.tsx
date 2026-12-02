import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.unmock("../auth");

import { AuthProvider, clearLogoutIntent, hasLogoutIntent, useAuth } from "../auth";

const LOGGED_OUT_KEY = "longhouse:logged-out";

function AuthHarness() {
  const { user, logout } = useAuth();
  return (
    <>
      <span>{user?.email ?? "signed out"}</span>
      <button type="button" onClick={() => void logout()}>
        Log out
      </button>
    </>
  );
}

const USER = {
  id: 1,
  email: "user@example.com",
  is_active: true,
  created_at: new Date(0).toISOString(),
};

const SIGNED_OUT = { "x-longhouse-signed-out": "1" };
const status = (user: typeof USER | null) =>
  new Response(JSON.stringify({ authenticated: user !== null, user }), { status: 200 });

function renderHarness() {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={queryClient}>
      <AuthProvider>
        <AuthHarness />
      </AuthProvider>
    </QueryClientProvider>,
  );
}

describe("logout intent", () => {
  const fetchMock = vi.fn<typeof fetch>();

  beforeEach(() => {
    window.localStorage.clear();
    fetchMock.mockReset();
    vi.stubGlobal("fetch", fetchMock);
  });

  afterEach(() => clearLogoutIntent());

  it("does not treat a legacy timestamp as the current logout sentinel", () => {
    window.localStorage.setItem(LOGGED_OUT_KEY, String(Date.now()));
    expect(hasLogoutIntent()).toBe(false);
  });

  it("gives way to the server: a completed sign-in clears a stale sign-out", async () => {
    window.localStorage.setItem(LOGGED_OUT_KEY, "1");
    fetchMock.mockResolvedValueOnce(status(USER));
    renderHarness();

    expect(await screen.findByText("user@example.com")).toBeInTheDocument();
    await waitFor(() => expect(hasLogoutIntent()).toBe(false));
  });

  it("signs out and remembers it was asked to", async () => {
    fetchMock
      .mockResolvedValueOnce(status(USER))
      .mockResolvedValueOnce(new Response(null, { status: 204, headers: SIGNED_OUT }));
    const onLogout = vi.fn();
    window.addEventListener("longhouse-auth-logout", onLogout);
    renderHarness();
    await userEvent.click(await screen.findByRole("button", { name: "Log out" }));

    expect(await screen.findByText("signed out")).toBeInTheDocument();
    expect(hasLogoutIntent()).toBe(true);
    expect(onLogout).toHaveBeenCalledOnce();
    window.removeEventListener("longhouse-auth-logout", onLogout);
  });

  it("signs out when the server cleared the cookies but could not revoke", async () => {
    fetchMock
      .mockResolvedValueOnce(status(USER))
      .mockResolvedValueOnce(new Response(null, { status: 503, headers: SIGNED_OUT }));
    renderHarness();
    await userEvent.click(await screen.findByRole("button", { name: "Log out" }));

    expect(await screen.findByText("signed out")).toBeInTheDocument();
    expect(hasLogoutIntent()).toBe(true);
  });

  it.each([
    ["the network is down", () => Promise.reject(new TypeError("network unavailable"))],
    ["a proxy answers for the server", () => Promise.resolve(new Response(null, { status: 502 }))],
  ])("does not claim to be signed out when %s", async (_name, answer) => {
    fetchMock.mockResolvedValueOnce(status(USER)).mockImplementationOnce(answer);
    renderHarness();
    await screen.findByText("user@example.com");
    await userEvent.click(screen.getByRole("button", { name: "Log out" }));

    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));
    expect(screen.getByText("user@example.com")).toBeInTheDocument();
    expect(hasLogoutIntent()).toBe(false);
  });

  it("follows a sign-out in another tab", async () => {
    fetchMock.mockResolvedValueOnce(status(USER));
    renderHarness();
    await screen.findByText("user@example.com");

    window.dispatchEvent(new StorageEvent("storage", { key: LOGGED_OUT_KEY, newValue: "1" }));

    expect(await screen.findByText("signed out")).toBeInTheDocument();
  });
});
