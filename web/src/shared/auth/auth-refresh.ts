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

// ---------------------------------------------------------------------------
// Refresh before the access cookie lapses
// ---------------------------------------------------------------------------
//
// The access cookie is HttpOnly and lives ten minutes. Refreshing only after a
// 401 meant the first request after it lapsed always failed: the presence
// heartbeat about ten to eleven minutes after sign-in, an event-stream
// reconnect after a deploy (which never refreshes at all). The server says how
// long the cookie has left (`/auth/status` `access_expires_in`, the refresh
// response's `expires_in`); the page refreshes a little before that.

/** Refresh this long before the cookie lapses, or a fifth of what is left when that is less. */
const REFRESH_LEAD_MS = 60_000;
/** A refresh the server could not answer is tried again this often until the cookie lapses. */
const REFRESH_RETRY_MS = 15_000;
// Shared with other tabs of the same tenant: the one that refreshed writes it,
// and a tab whose own timer fires later sees the cookie is fresh and waits.
const ACCESS_EXPIRY_KEY = "longhouse:access-expires-at";

let accessExpiresAtMs: number | null = null;
let accessRefreshAtMs: number | null = null;
let accessRefreshTimer: ReturnType<typeof setTimeout> | null = null;
let wakeListenersInstalled = false;

function readSharedExpiry(): number | null {
  try {
    const value = Number(window.localStorage.getItem(ACCESS_EXPIRY_KEY));
    return Number.isFinite(value) && value > 0 ? value : null;
  } catch {
    return null;
  }
}

function writeSharedExpiry(value: number | null): void {
  try {
    if (value === null) window.localStorage.removeItem(ACCESS_EXPIRY_KEY);
    else window.localStorage.setItem(ACCESS_EXPIRY_KEY, String(value));
  } catch {
    // Without storage each tab keeps its own schedule.
  }
}

function clearAccessRefreshTimer(): void {
  if (accessRefreshTimer !== null) clearTimeout(accessRefreshTimer);
  accessRefreshTimer = null;
}

/** Adopt a later expiry another tab recorded; true when it moved. */
function adoptSharedExpiry(): boolean {
  const shared = readSharedExpiry();
  if (shared === null || accessExpiresAtMs === null || shared <= accessExpiresAtMs) return false;
  setAccessExpiry(shared, Date.now(), false);
  return true;
}

function setAccessExpiry(expiresAtMs: number, nowMs: number, share: boolean): void {
  accessExpiresAtMs = expiresAtMs;
  const remaining = Math.max(0, expiresAtMs - nowMs);
  accessRefreshAtMs = expiresAtMs - Math.min(REFRESH_LEAD_MS, remaining / 5);
  if (share) writeSharedExpiry(expiresAtMs);
  installWakeListeners();
  scheduleAccessRefresh(accessRefreshAtMs - nowMs);
}

function scheduleAccessRefresh(delayMs: number): void {
  clearAccessRefreshTimer();
  accessRefreshTimer = setTimeout(() => {
    accessRefreshTimer = null;
    void refreshAccessIfDue();
  }, Math.max(0, delayMs));
}

function accessRefreshDue(nowMs = Date.now()): boolean {
  adoptSharedExpiry();
  return accessRefreshAtMs !== null && nowMs >= accessRefreshAtMs;
}

function installWakeListeners(): void {
  if (wakeListenersInstalled || typeof window === "undefined") return;
  wakeListenersInstalled = true;
  // A hidden tab's timers are throttled and a sleeping laptop runs none, so
  // the cookie can lapse with the timer still pending. Check on the way back.
  const onWake = () => {
    if (typeof document !== "undefined" && document.visibilityState === "hidden") return;
    void refreshAccessIfDue();
  };
  document.addEventListener("visibilitychange", onWake);
  window.addEventListener("online", onWake);
  window.addEventListener("focus", onWake);
}

/**
 * Record how long the access cookie has left (seconds, from the server), and
 * refresh shortly before it lapses. Null or missing (auth disabled, a bearer
 * credential) leaves the 401 path as the only refresh.
 */
export function noteAccessExpiry(expiresInSeconds: number | null | undefined, nowMs = Date.now()): void {
  if (typeof expiresInSeconds !== "number" || !Number.isFinite(expiresInSeconds) || expiresInSeconds < 0) return;
  setAccessExpiry(nowMs + expiresInSeconds * 1000, nowMs, true);
}

/** Stop refreshing ahead of expiry (sign-out). */
export function stopAccessRefresh(): void {
  clearAccessRefreshTimer();
  accessExpiresAtMs = null;
  accessRefreshAtMs = null;
  writeSharedExpiry(null);
}

/**
 * Refresh now when the cookie is due (or already lapsed), else do nothing.
 * Returns the refresh in flight, or null when none was needed, so a caller
 * that only reconnects can stay synchronous in the common case.
 */
export function refreshAccessIfDue(): Promise<void> | null {
  if (!accessRefreshDue()) {
    if (accessRefreshAtMs !== null && accessRefreshTimer === null) {
      scheduleAccessRefresh(accessRefreshAtMs - Date.now());
    }
    return null;
  }
  return refreshAccessToken({ onlyIfDue: true }).then(
    (refreshed) => {
      // A definitive rejection: the session is over. The next request's 401
      // and the auth-status query own what happens next.
      if (!refreshed) stopAccessRefresh();
    },
    () => {
      // The server could not answer. Try again while the cookie still holds;
      // after that a 401 refreshes as before.
      if (accessExpiresAtMs !== null && Date.now() < accessExpiresAtMs) {
        scheduleAccessRefresh(REFRESH_RETRY_MS);
      }
    },
  );
}

/** Test seam: forget every schedule. */
export function resetAccessRefreshForTests(): void {
  clearAccessRefreshTimer();
  accessExpiresAtMs = null;
  accessRefreshAtMs = null;
}

async function noteRefreshResponse(res: Response): Promise<void> {
  try {
    const body = (await res.clone().json()) as { expires_in?: unknown } | null;
    noteAccessExpiry(typeof body?.expires_in === "number" ? body.expires_in : null);
  } catch {
    // An unreadable body leaves the schedule as it was; a 401 still refreshes.
  }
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
  if (res.ok) await noteRefreshResponse(res);
  return res.ok;
}

async function lockedRefresh(onlyIfDue: boolean): Promise<boolean> {
  // A refresh ahead of expiry re-checks once it holds the lock: another tab
  // may have refreshed while this one waited, and rotating again is waste.
  const run = (signal: AbortSignal) => (onlyIfDue && !accessRefreshDue() ? Promise.resolve(true) : doRefresh(signal));
  const controller = new AbortController();
  refreshController = controller;
  const timeout = setTimeout(() => controller.abort(), AUTH_REQUEST_TIMEOUT_MS);
  try {
    if (typeof navigator === "undefined" || !navigator.locks) {
      await tabLogout;
      return await run(controller.signal);
    }
    return await navigator.locks.request(
      AUTH_LOCK_NAME,
      { mode: "exclusive", signal: controller.signal },
      () => run(controller.signal),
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
export function refreshAccessToken(options: { onlyIfDue?: boolean } = {}): Promise<boolean> {
  refreshPromise ??= lockedRefresh(options.onlyIfDue === true).finally(() => {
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
  stopAccessRefresh();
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
