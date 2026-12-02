/**
 * Single-flight 401 interceptor with automatic token refresh.
 *
 * Refresh and logout share one lock (browser-wide where Web Locks exist, per tab
 * over plain http), so a refresh response does not install cookies after a logout
 * cleared them. The server owns the rest:
 * it replays a rotation whose response was lost and rejects a revoked family.
 */

import { config } from "@/shared/lib/config";
import { replaceWithLoginUrl } from "./loginRedirect";
import { requestNativeAuth } from "./nativeAuthBridge";

const AUTH_LOCK_NAME = "longhouse-auth-refresh";
export const AUTH_REQUEST_TIMEOUT_MS = 15_000;

let refreshPromise: Promise<boolean> | null = null;
let refreshController: AbortController | null = null;
// Web Locks need a secure context. Over plain http (self-host on a LAN) this
// orders refresh and logout within the tab instead.
let tabLogout: Promise<unknown> | null = null;

export class RefreshUnavailableError extends Error {
  constructor() {
    super("Authentication service temporarily unavailable");
    this.name = "RefreshUnavailableError";
  }
}

function isTransientRefreshStatus(status: number): boolean {
  return status === 408 || status === 409 || status === 425 || status === 429 || status >= 500;
}

async function doRefresh(signal: AbortSignal): Promise<boolean> {
  let res: Response;
  try {
    res = await fetch(`${config.apiBaseUrl}/auth/refresh`, {
      method: "POST",
      credentials: "include",
      headers: { "X-Longhouse-Auth": "1" },
      signal,
    });
  } catch {
    throw new RefreshUnavailableError();
  }
  if (signal.aborted || isTransientRefreshStatus(res.status)) {
    throw new RefreshUnavailableError();
  }
  return res.ok;
}

async function lockedRefresh(): Promise<boolean> {
  const controller = new AbortController();
  refreshController = controller;
  const timeout = setTimeout(() => controller.abort(), AUTH_REQUEST_TIMEOUT_MS);
  try {
    if (typeof navigator === "undefined" || !navigator.locks) {
      await tabLogout;
      return await doRefresh(controller.signal);
    }
    return await navigator.locks.request(
      AUTH_LOCK_NAME,
      { mode: "exclusive", signal: controller.signal },
      () => doRefresh(controller.signal),
    );
  } catch (error) {
    // A logout in any tab takes the lock away; drop the response with it.
    const superseded = error instanceof DOMException && error.name === "AbortError";
    controller.abort();
    if (superseded) throw new RefreshUnavailableError();
    throw error;
  } finally {
    clearTimeout(timeout);
    refreshController = null;
  }
}

/**
 * Attempt a single-flight token refresh. Returns true if a new AT was issued.
 */
export function refreshAccessToken(): Promise<boolean> {
  refreshPromise ??= lockedRefresh().finally(() => {
    refreshPromise = null;
  });
  return refreshPromise;
}

/**
 * Run a logout request with every refresh stopped. Logout takes the lock from a
 * refresh in flight, which aborts it. If the server had already rotated, this
 * browser still holds the previous token, and logout accepts that one.
 */
export async function withRefreshesStopped<T>(operation: () => Promise<T>): Promise<T> {
  refreshController?.abort();
  const started: Promise<T>[] = [];
  const run = () => {
    const result = operation();
    started.push(result);
    return result;
  };
  if (typeof navigator === "undefined" || !navigator.locks) {
    const result = run();
    tabLogout = result.catch(() => undefined);
    return result;
  }
  try {
    return await navigator.locks.request(AUTH_LOCK_NAME, { mode: "exclusive", steal: true }, run);
  } catch (error) {
    // A logout in another tab took the lock too. This one is still running, and
    // its own result is the answer.
    if (started.length > 0) return started[0];
    throw error;
  }
}

// ---------------------------------------------------------------------------
// Intercepted fetch
// ---------------------------------------------------------------------------

/**
 * Drop-in replacement for `fetch()` that transparently retries on 401
 * after a silent token refresh.
 *
 * Use this for any browser-authenticated API call that should survive
 * access-token expiry.
 */
export async function fetchWithRefresh(
  input: RequestInfo | URL,
  init?: RequestInit,
): Promise<Response> {
  // Keep the original fetch arguments for callers/tests that inspect them, but
  // materialize a replayable Request before the first attempt. This preserves
  // one-shot bodies for the retry without changing the public fetch shape.
  const request = new Request(
    input instanceof Request
      ? input
      : new URL(input instanceof URL ? input.href : input, window.location.origin),
    init,
  );
  if (["POST", "PUT", "PATCH", "DELETE"].includes(request.method) && !request.headers.has("X-Longhouse-Auth")) {
    request.headers.set("X-Longhouse-Auth", "1");
  }
  const response = await fetch(request.clone());

  if (response.status !== 401) {
    return response;
  }

  // Do not retry auth endpoints. Match the pathname, not the raw URL, so a
  // return_to query value containing "/auth/logout" cannot suppress refresh.
  if (/(^|\/)auth\//.test(new URL(request.url, window.location.origin).pathname)) {
    return response;
  }

  let refreshed: boolean;
  try {
    refreshed = await refreshAccessToken();
  } catch (error) {
    if (error instanceof RefreshUnavailableError) {
      return response;
    }
    throw error;
  }
  if (!refreshed) {
    // A definitive refresh rejection means the session is dead. Transient
    // refresh failures return the original 401 above and leave auth intact.
    const returnTo = window.location.pathname + window.location.search + window.location.hash;
    if (!requestNativeAuth(returnTo)) {
      replaceWithLoginUrl(returnTo);
    }
    return response;
  }

  // A refreshed cookie can still race with a server-side revocation or a
  // route-specific authorization failure. Do not turn that single response
  // into a global logout; the auth-status query owns session invalidation.
  return fetch(request.clone());
}
