/**
 * A Longhouse that is starting up or catching up answers reads with a 503 whose
 * code is `catalog_unavailable` (and sends `Retry-After`). That is a wait, not
 * a failure: the data is intact and the answer is coming. These helpers let the
 * data layer keep what it has on screen and ask again on the server's pace.
 *
 * `runtime_restarting` is deliberately not here. It means "retry this send" to
 * the host-link layer and has its own banner.
 */
import { shouldRetryQuery } from "@/app/queryRetry";
import { ApiError } from "./base";

const TRANSIENT_CATALOG_CODES = new Set(["catalog_unavailable", "storage_lane_busy"]);

/** Ceiling for any single wait, whatever the server asks for. */
const MAX_DELAY_MS = 30_000;
const DEFAULT_DELAY_MS = 5_000;
/** About 15 minutes at the ceiling; past that the failure is shown. */
export const MAX_CATALOG_RETRIES = 30;

export function apiErrorCode(body: unknown): string | null {
  if (!body || typeof body !== "object") return null;
  const record = body as { code?: unknown; detail?: unknown };
  if (typeof record.code === "string") return record.code;
  const detail = record.detail;
  if (detail && typeof detail === "object" && typeof (detail as { code?: unknown }).code === "string") {
    return (detail as { code: string }).code;
  }
  return null;
}

/** A 503 saying the catalog is not ready yet, from the server or from structured send errors. */
export function isTransientCatalogCode(code: string | null | undefined): boolean {
  return code != null && TRANSIENT_CATALOG_CODES.has(code);
}

/** Restart and reachability codes have their own surfaces (the host-link banner, the API pill). */
const NOT_A_CATALOG_WAIT = new Set(["runtime_restarting", "runtime_unreachable"]);

/** The server marked this answer `retryable`: a busy catalog, a read that ran out its budget, a request it timed out. */
function saysRetryable(body: unknown): boolean {
  if (!body || typeof body !== "object") return false;
  const record = body as { retryable?: unknown; detail?: unknown };
  if (record.retryable === true) return true;
  const detail = record.detail;
  return Boolean(detail && typeof detail === "object" && (detail as { retryable?: unknown }).retryable === true);
}

export function isTransientCatalogError(error: unknown): boolean {
  if (!(error instanceof ApiError) || error.status !== 503) return false;
  const code = apiErrorCode(error.body);
  if (isTransientCatalogCode(code)) return true;
  // After a deploy the catalog can be busy for a minute or two: reads answer
  // resource_exhausted, deadline_exceeded or a request timeout, all marked
  // retryable. Treating only catalog_unavailable as a wait showed
  // "Couldn't refresh" with a Retry button for each of them.
  return saysRetryable(error.body) && !(code != null && NOT_A_CATALOG_WAIT.has(code));
}

/**
 * Wait before retry number `failureCount` (0 for the first retry): the
 * server's Retry-After (default 5 s) stretched by a quarter per failed try,
 * capped, with a little jitter so many tabs do not return in lockstep.
 */
export function catalogRetryDelayMs(
  failureCount: number,
  error: unknown,
  random: () => number = Math.random,
): number {
  const hinted = error instanceof ApiError && error.retryAfterSeconds != null ? error.retryAfterSeconds * 1_000 : DEFAULT_DELAY_MS;
  const base = Math.max(1_000, hinted);
  const grown = base * (1 + Math.min(failureCount, 8) * 0.25);
  return Math.min(MAX_DELAY_MS, Math.round(grown * (0.9 + random() * 0.2)));
}

/** fetch rejects with a TypeError when the network fails; a deadline aborts with a DOMException. */
function isNetworkFailure(error: unknown): boolean {
  return error instanceof TypeError || (error instanceof DOMException && (error.name === "TimeoutError" || error.name === "AbortError"));
}

/**
 * Retry rule for reads that must outlast a restart. A catalog wait, a network
 * failure and a timeout keep going up to the cap; any other answer gets React
 * Query's usual few tries, so a real server error still surfaces quickly.
 */
export function shouldRetryAcrossRestart(failureCount: number, error: unknown): boolean {
  if (isTransientCatalogError(error) || isNetworkFailure(error)) {
    return failureCount < MAX_CATALOG_RETRIES;
  }
  return shouldRetryQuery(failureCount, error);
}

/** Retry delay that follows Retry-After for a catalog wait, and React Query's own backoff otherwise. */
export function retryDelayAcrossRestart(failureCount: number, error: unknown): number {
  if (isTransientCatalogError(error)) return catalogRetryDelayMs(failureCount, error);
  return Math.min(1_000 * 2 ** failureCount, 15_000);
}
