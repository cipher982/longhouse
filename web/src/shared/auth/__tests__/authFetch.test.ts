import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as loginRedirect from "../loginRedirect";
import { fetchWithAuth } from "../authFetch";

describe("fetchWithAuth", () => {
  beforeEach(() => {
    vi.stubGlobal("fetch", vi.fn());
    window.history.replaceState({}, "", "/timeline/abc?view=compact#notes");
  });

  afterEach(() => {
    delete window.LonghouseNativeAuth;
    vi.restoreAllMocks();
  });

  it("sends the browser to sign in on 401 without calling anything else", async () => {
    const fetchMock = vi.mocked(fetch).mockResolvedValueOnce(new Response(null, { status: 401 }));
    const replaceSpy = vi.spyOn(loginRedirect, "replaceWithLoginUrl").mockImplementation(() => {});

    const response = await fetchWithAuth("/api/users/me");

    expect(response.status).toBe(401);
    expect(replaceSpy).toHaveBeenCalledWith("/timeline/abc?view=compact#notes");
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(String((fetchMock.mock.calls[0]?.[0] as Request).url)).not.toContain("refresh");
  });

  it("hands sign-in to the native bridge in the iOS shell", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(new Response(null, { status: 401 }));
    const requestAuth = vi.fn();
    window.LonghouseNativeAuth = { requestAuth };
    const replaceSpy = vi.spyOn(loginRedirect, "replaceWithLoginUrl").mockImplementation(() => {});

    await fetchWithAuth("/api/users/me");

    expect(requestAuth).toHaveBeenCalledWith({ return_to: "/timeline/abc?view=compact#notes" });
    expect(replaceSpy).not.toHaveBeenCalled();
  });

  it("leaves a 401 from an auth endpoint to its caller", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(new Response(null, { status: 401 }));
    const replaceSpy = vi.spyOn(loginRedirect, "replaceWithLoginUrl").mockImplementation(() => {});

    await fetchWithAuth("/api/auth/logout", { method: "POST" });

    expect(replaceSpy).not.toHaveBeenCalled();
  });

  it("sends cookies and the auth header on writes only", async () => {
    const fetchMock = vi.mocked(fetch).mockImplementation(async () => new Response(null, { status: 200 }));
    const replaceSpy = vi.spyOn(loginRedirect, "replaceWithLoginUrl").mockImplementation(() => {});

    await fetchWithAuth("/api/users/me", { method: "PATCH", body: "{}" });
    await fetchWithAuth("/api/users/me");

    const write = fetchMock.mock.calls[0]?.[0] as Request;
    const read = fetchMock.mock.calls[1]?.[0] as Request;
    expect(write.credentials).toBe("include");
    expect(write.headers.get("X-Longhouse-Auth")).toBe("1");
    expect(read.credentials).toBe("include");
    expect(read.headers.has("X-Longhouse-Auth")).toBe(false);
    expect(replaceSpy).not.toHaveBeenCalled();
  });
});
