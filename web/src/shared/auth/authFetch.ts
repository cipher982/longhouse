/**
 * `fetch()` for browser-authenticated API calls. The session is an HttpOnly
 * cookie that lasts until logout or 30 days idle, so a 401 always means
 * "sign in again": nothing is refreshed or retried.
 */

import { replaceWithLoginUrl } from "./loginRedirect";
import { requestNativeAuth } from "./nativeAuthBridge";

export const AUTH_REQUEST_TIMEOUT_MS = 15_000;

export async function fetchWithAuth(input: RequestInfo | URL, init?: RequestInit): Promise<Response> {
  const request = new Request(
    input instanceof Request
      ? input
      : new URL(input instanceof URL ? input.href : input, window.location.origin),
    { credentials: "include", ...init },
  );
  if (["POST", "PUT", "PATCH", "DELETE"].includes(request.method) && !request.headers.has("X-Longhouse-Auth")) {
    request.headers.set("X-Longhouse-Auth", "1");
  }
  const response = await fetch(request);

  // Match the pathname so a return_to value containing "/auth/" cannot matter.
  // Auth endpoints answer 401 for a wrong password; the sign-in page handles that.
  if (response.status === 401 && !/(^|\/)auth\//.test(new URL(request.url).pathname)) {
    const returnTo = window.location.pathname + window.location.search + window.location.hash;
    if (!requestNativeAuth(returnTo)) replaceWithLoginUrl(returnTo);
  }
  return response;
}
