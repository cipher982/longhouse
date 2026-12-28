import { observeServerDate } from "@/shared/lib/dateUtils";
import { config } from "@/shared/lib/config";
import { fetchWithAuth } from "@/shared/auth/authFetch";
import { logger } from "@/shared/lib/logger";
import {
  observeHostLinkApiError,
  observeHostLinkSuccessfulWrite,
} from "@/shared/hostLink/store";

export const DEMO_READ_ONLY_MESSAGE =
  "This is a demo. You can browse sessions, but changes and session control are disabled.";

export function isDemoReadOnlyBody(body: unknown): body is { error?: string; demo?: boolean } {
  return Boolean(
    body
      && typeof body === "object"
      && "demo" in body
      && (body as { demo?: unknown }).demo === true,
  );
}

export class ApiError extends Error {
  readonly status: number;
  readonly url: string;
  readonly body: unknown;
  /** The server's Retry-After hint in seconds, when it sent one. */
  readonly retryAfterSeconds: number | null;

  constructor({
    url,
    status,
    body,
    retryAfterSeconds = null,
  }: {
    url: string;
    status: number;
    body: unknown;
    retryAfterSeconds?: number | null;
  }) {
    const detailMessage = formatApiErrorMessage(status, body);
    super(detailMessage);
    this.name = "ApiError";
    this.status = status;
    this.url = url;
    this.body = body;
    this.retryAfterSeconds = retryAfterSeconds;

    logger.error(`[API] ${detailMessage}`, { url, status, body });
  }
}

function formatApiErrorMessage(status: number, body: unknown): string {
  let detailMessage = `Request failed (${status})`;
  if (isDemoReadOnlyBody(body)) {
    detailMessage = DEMO_READ_ONLY_MESSAGE;
  } else if (body && typeof body === "object" && "detail" in body) {
    const detail = (body as { detail?: unknown }).detail;
    if (typeof detail === "string") {
      detailMessage = detail;
    } else if (Array.isArray(detail)) {
      const validationMessages = detail
        .map(formatValidationDetail)
        .filter((message): message is string => Boolean(message));
      if (validationMessages.length) {
        detailMessage = validationMessages.join("; ");
      }
    } else if (
      detail
      && typeof detail === "object"
      && "message" in detail
      && typeof detail.message === "string"
    ) {
      detailMessage = detail.message;
    }
  } else if (body && typeof body === "object" && "error" in body && typeof body.error === "string") {
    detailMessage = body.error;
  } else if (body && typeof body === "object" && "code" in body && typeof body.code === "string") {
    if (body.code === "runtime_unreachable") {
      detailMessage = "Can't reach Longhouse (runtime unreachable)";
    } else if (body.code === "runtime_restarting") {
      detailMessage = "Longhouse is restarting";
    } else {
      detailMessage = `Request failed (${status}: ${body.code})`;
    }
  }

  return detailMessage;
}

function formatValidationDetail(detail: unknown): string | null {
  if (!detail || typeof detail !== "object") return null;
  const item = detail as { loc?: unknown; msg?: unknown; message?: unknown };
  const message =
    typeof item.msg === "string"
      ? item.msg
      : typeof item.message === "string"
        ? item.message
        : null;
  if (!message) return null;

  if (!Array.isArray(item.loc)) return message;
  const path = item.loc
    .map((part) => String(part))
    .filter((part) => part !== "body" && part !== "query" && part !== "path")
    .join(".");
  return path ? `${path}: ${message}` : message;
}

/** Retry-After as whole seconds; the HTTP-date form is not used by Longhouse. */
function parseRetryAfterSeconds(value: string | null): number | null {
  if (!value) return null;
  const seconds = Number(value);
  return Number.isFinite(seconds) && seconds >= 0 ? seconds : null;
}

export function buildUrl(path: string): string {
  let normalizedPath = path.startsWith("/") ? path : `/${path}`;
  const base = config.apiBaseUrl.replace(/\/+$/, "");
  const prefix = base || "/api";

  // Guard against double prefix (e.g. passing "/api/foo" when prefix is "/api")
  if (prefix && normalizedPath.startsWith(`${prefix}/`)) {
    normalizedPath = normalizedPath.slice(prefix.length);
  }

  if (base.startsWith("http")) {
    return `${base}${normalizedPath}`;
  }

  return `${prefix}${normalizedPath}`;
}

/**
 * A tenant restart (a deploy) answers reads with a 503 carrying Retry-After,
 * or the edge answers 502, for a few seconds. A read is safe to repeat, so it
 * waits that out here instead of surfacing an error the user would see. Writes
 * are not repeated: their callers own retry and queueing. Past the budget the
 * last answer goes to the caller as usual, where React Query's retry and the
 * host-link banner take over.
 */
export const RESTART_RETRY_BUDGET_MS = 12_000;
const RESTART_RETRY_MAX_DELAY_MS = 4_000;
const RESTART_RETRY_MIN_DELAY_MS = 500;

function isRestartAnswer(response: Response): boolean {
  if (response.status === 502) return true;
  return response.status === 503 && response.headers.has("retry-after");
}

function restartDelayMs(response: Response | null, attempt: number): number {
  const hinted = response ? parseRetryAfterSeconds(response.headers.get("retry-after")) : null;
  const base = hinted != null ? hinted * 1_000 : RESTART_RETRY_MIN_DELAY_MS * 2 ** attempt;
  const jittered = base * (0.8 + Math.random() * 0.4);
  return Math.min(RESTART_RETRY_MAX_DELAY_MS, Math.max(RESTART_RETRY_MIN_DELAY_MS, Math.round(jittered)));
}

function sleep(ms: number, signal: AbortSignal | null | undefined): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(signal.reason ?? new DOMException("Aborted", "AbortError"));
      return;
    }
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    const onAbort = () => {
      clearTimeout(timer);
      reject(signal?.reason ?? new DOMException("Aborted", "AbortError"));
    };
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

async function fetchRidingOutRestart(url: string, init: RequestInit): Promise<Response> {
  const method = (init.method ?? "GET").toUpperCase();
  if (method !== "GET" && method !== "HEAD") return fetchWithAuth(url, init);
  const deadline = Date.now() + RESTART_RETRY_BUDGET_MS;
  for (let attempt = 0; ; attempt += 1) {
    let response: Response;
    try {
      response = await fetchWithAuth(url, init);
    } catch (error) {
      // fetch rejects with a TypeError when the connection drops mid-restart.
      if (!(error instanceof TypeError) || init.signal?.aborted) throw error;
      const delay = restartDelayMs(null, attempt);
      if (Date.now() + delay > deadline) throw error;
      await sleep(delay, init.signal);
      continue;
    }
    if (!isRestartAnswer(response)) return response;
    const delay = restartDelayMs(response, attempt);
    if (Date.now() + delay > deadline) return response;
    void response.body?.cancel().catch(() => undefined);
    await sleep(delay, init.signal);
  }
}

export async function request<T>(
  path: string,
  init?: RequestInit,
  // A read sent as a POST. A draining host still answers reads, so its success
  // is no evidence that the host takes writes and must not wake queued sends.
  { readOnly = false }: { readOnly?: boolean } = {},
): Promise<T> {
  const url = buildUrl(path);
  const headers = new Headers(init?.headers);

  if (!headers.has("Content-Type") && init?.body && !(init.body instanceof FormData)) {
    headers.set("Content-Type", "application/json");
  }

  const requestAt = performance.now();
  const response = await fetchRidingOutRestart(url, {
    ...init,
    headers,
    credentials: 'include',
  });

  if (response.ok && !response.headers.has("age") && url.includes("/api/timeline/")) {
    observeServerDate(response.headers.get("date"), performance.now() - requestAt);
  }
  const hasBody = response.status !== 204 && response.status !== 205;
  const contentType = response.headers.get("content-type") ?? "";
  const expectsJson = contentType.includes("application/json");
  let data: unknown = undefined;

  if (hasBody) {
    try {
      if (expectsJson) {
        data = await response.json();
      } else {
        const text = await response.text();
        data = text.length > 0 ? text : undefined;
      }
    } catch (error) {
      if (!response.ok) {
        throw new ApiError({ url, status: response.status, body: data });
      }
      throw error instanceof Error ? error : new Error("Failed to parse response body");
    }
  }

  if (!response.ok) {
    observeHostLinkApiError(response.status, data);
    throw new ApiError({
      url,
      status: response.status,
      body: data,
      retryAfterSeconds: parseRetryAfterSeconds(response.headers.get("retry-after")),
    });
  }

  const method = (init?.method ?? "GET").toUpperCase();
  if (!readOnly && method !== "GET" && method !== "HEAD" && method !== "OPTIONS") {
    observeHostLinkSuccessfulWrite();
  }

  return data as T;
}
