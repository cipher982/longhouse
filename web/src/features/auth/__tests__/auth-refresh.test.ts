import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as loginRedirect from "../loginRedirect";
import { fetchWithRefresh, refreshAccessToken, withRefreshesStopped } from "../auth-refresh";

describe("fetchWithRefresh", () => {
  beforeEach(() => {
    window.localStorage.clear();
    window.sessionStorage.clear();
    vi.stubGlobal("fetch", vi.fn());
    window.history.replaceState({}, "", "/timeline/abc?view=compact#notes");
  });

  afterEach(() => {
    window.localStorage.clear();
    window.sessionStorage.clear();
    delete window.LonghouseNativeAuth;
    vi.restoreAllMocks();
  });

  it("hands auth back to the native bridge when refresh fails", async () => {
    const fetchMock = vi.mocked(fetch);
    fetchMock
      .mockResolvedValueOnce(new Response(null, { status: 401 }))
      .mockResolvedValueOnce(new Response(null, { status: 401 }));

    const requestAuth = vi.fn();
    window.LonghouseNativeAuth = { requestAuth };
    const replaceSpy = vi.spyOn(loginRedirect, "replaceWithLoginUrl").mockImplementation(() => {});

    const response = await fetchWithRefresh("/api/users/me");

    expect(response.status).toBe(401);
    expect(requestAuth).toHaveBeenCalledWith({
      return_to: "/timeline/abc?view=compact#notes",
    });
    expect(fetchMock.mock.calls[1]?.[1]).toEqual(
      expect.objectContaining({
        headers: { "X-Longhouse-Auth": "1" },
      }),
    );
    expect(replaceSpy).not.toHaveBeenCalled();
  });

  it("falls back to the browser login route when no native bridge exists", async () => {
    const fetchMock = vi.mocked(fetch);
    fetchMock
      .mockResolvedValueOnce(new Response(null, { status: 401 }))
      .mockResolvedValueOnce(new Response(null, { status: 401 }));

    const replaceSpy = vi.spyOn(loginRedirect, "replaceWithLoginUrl").mockImplementation(() => {});

    const response = await fetchWithRefresh("/api/users/me");

    expect(response.status).toBe(401);
    expect(replaceSpy).toHaveBeenCalledWith("/timeline/abc?view=compact#notes");
  });

  it("replays a one-shot request body after a successful refresh", async () => {
    const fetchMock = vi.mocked(fetch);
    fetchMock
      .mockResolvedValueOnce(new Response(null, { status: 401 }))
      .mockResolvedValueOnce(new Response(null, { status: 200 }))
      .mockResolvedValueOnce(new Response(null, { status: 204 }));

    const response = await fetchWithRefresh("/api/users/me", {
      method: "POST",
      credentials: "include",
      headers: { "Content-Type": "text/plain" },
      body: "one-shot-body",
    });
    const initialRequest = fetchMock.mock.calls[0]?.[0];
    expect(initialRequest).toBeInstanceOf(Request);
    expect((initialRequest as Request).headers.get("X-Longhouse-Auth")).toBe("1");

    expect(response.status).toBe(204);
    expect(fetchMock).toHaveBeenCalledTimes(3);
    const replay = fetchMock.mock.calls[2]?.[0];
    expect(replay).toBeInstanceOf(Request);
    expect((replay as Request).credentials).toBe("include");
    expect(await (replay as Request).text()).toBe("one-shot-body");
  });

  it("does not turn a control-plane outage into a logout", async () => {
    const fetchMock = vi.mocked(fetch);
    fetchMock
      .mockResolvedValueOnce(new Response(null, { status: 401 }))
      .mockResolvedValueOnce(new Response(null, { status: 503 }));

    const replaceSpy = vi.spyOn(loginRedirect, "replaceWithLoginUrl").mockImplementation(() => {});
    const requestAuth = vi.fn();
    window.LonghouseNativeAuth = { requestAuth };

    const response = await fetchWithRefresh("/api/users/me");

    expect(response.status).toBe(401);
    expect(replaceSpy).not.toHaveBeenCalled();
    expect(requestAuth).not.toHaveBeenCalled();
  });
});

describe("refresh and logout share one lock", () => {
  // jsdom has no Web Locks: an exclusive queue whose holder loses to `steal`.
  function installLocks() {
    let tail: Promise<unknown> = Promise.resolve();
    let evict = () => {};
    vi.stubGlobal("navigator", {
      locks: {
        request: (
          _name: string,
          options: { steal?: boolean },
          callback: () => Promise<unknown>,
        ) => {
          if (options.steal) evict();
          const evicted = new Promise((_, reject) => {
            evict = () => reject(new DOMException("stolen", "AbortError"));
          });
          const turn = (options.steal ? Promise.resolve() : tail).then(callback);
          tail = turn.catch(() => undefined);
          return Promise.race([turn, evicted]);
        },
      },
    });
  }

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  function stallFetch(): AbortSignal[] {
    const signals: AbortSignal[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(
        (_input: RequestInfo | URL, init?: RequestInit) =>
          new Promise<Response>((_resolve, reject) => {
            const signal = init?.signal as AbortSignal;
            signals.push(signal);
            signal.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")));
          }),
      ),
    );
    return signals;
  }

  it.each([
    ["with Web Locks", true],
    ["without Web Locks (plain http)", false],
  ])("logout stops a refresh in flight instead of waiting for it, %s", async (_name, locks) => {
    if (locks) installLocks();
    else vi.stubGlobal("navigator", {});
    const signals = stallFetch();
    const refresh = refreshAccessToken();
    const refused = expect(refresh).rejects.toThrow("temporarily unavailable");
    await vi.waitFor(() => expect(signals).toHaveLength(1));

    expect(await withRefreshesStopped(async () => "signed out")).toBe("signed out");

    await refused;
    expect(signals[0]?.aborted).toBe(true);
  });

  it.each([
    ["with Web Locks", true],
    ["without Web Locks (plain http)", false],
  ])("holds a new refresh until logout has finished, %s", async (_name, locks) => {
    if (locks) installLocks();
    else vi.stubGlobal("navigator", {});
    const fetchMock = vi.fn(async () => new Response(null, { status: 401 }));
    vi.stubGlobal("fetch", fetchMock);
    let finish = () => {};
    const logout = withRefreshesStopped(() => new Promise<void>((resolve) => (finish = resolve)));
    const refresh = refreshAccessToken();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(fetchMock).not.toHaveBeenCalled();

    finish();
    await logout;
    expect(await refresh).toBe(false);
    expect(fetchMock).toHaveBeenCalledOnce();
  });

  it("reports its own result when another tab's logout takes the lock", async () => {
    installLocks();
    let finish = (_result: string) => {};
    const first = withRefreshesStopped(
      () => new Promise<string>((resolve) => (finish = resolve)),
    );
    await Promise.resolve();
    await withRefreshesStopped(async () => "other tab");
    finish("this tab");

    expect(await first).toBe("this tab");
  });
});
