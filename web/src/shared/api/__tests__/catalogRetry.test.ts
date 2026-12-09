import { describe, expect, it } from "vitest";

import { ApiError } from "../base";
import {
  MAX_CATALOG_RETRIES,
  catalogRetryDelayMs,
  isTransientCatalogError,
  retryDelayAcrossRestart,
  shouldRetryAcrossRestart,
} from "../catalogRetry";

const catalogDown = (retryAfterSeconds: number | null = 5) =>
  new ApiError({
    url: "/api/timeline/sessions",
    status: 503,
    body: { detail: { code: "catalog_unavailable", message: "starting", retryable: true } },
    retryAfterSeconds,
  });

describe("catalog retry", () => {
  it("treats catalog_unavailable and storage_lane_busy 503s as transient, and runtime_restarting as not", () => {
    expect(isTransientCatalogError(catalogDown())).toBe(true);
    expect(
      isTransientCatalogError(
        new ApiError({ url: "/x", status: 503, body: { detail: { code: "storage_lane_busy" } } }),
      ),
    ).toBe(true);
    expect(
      isTransientCatalogError(new ApiError({ url: "/x", status: 503, body: { code: "runtime_restarting" } })),
    ).toBe(false);
    expect(isTransientCatalogError(new ApiError({ url: "/x", status: 500, body: { detail: "boom" } }))).toBe(false);
  });

  it("follows Retry-After, grows slowly and never passes the ceiling", () => {
    const mid = () => 0.5;
    expect(catalogRetryDelayMs(0, catalogDown(5), mid)).toBe(5_000);
    expect(catalogRetryDelayMs(4, catalogDown(5), mid)).toBe(10_000);
    expect(catalogRetryDelayMs(0, catalogDown(null), mid)).toBe(5_000);
    expect(catalogRetryDelayMs(0, catalogDown(120), mid)).toBe(30_000);
    expect(catalogRetryDelayMs(8, catalogDown(0), mid)).toBeGreaterThanOrEqual(1_000);
    expect(retryDelayAcrossRestart(2, new Error("x"))).toBe(4_000);
  });

  it("keeps retrying a catalog wait and a network failure, but not a 4xx or a plain server error for long", () => {
    expect(shouldRetryAcrossRestart(20, catalogDown())).toBe(true);
    expect(shouldRetryAcrossRestart(MAX_CATALOG_RETRIES, catalogDown())).toBe(false);
    expect(shouldRetryAcrossRestart(10, new TypeError("Failed to fetch"))).toBe(true);
    expect(shouldRetryAcrossRestart(0, new DOMException("t", "TimeoutError"))).toBe(true);
    expect(shouldRetryAcrossRestart(0, new ApiError({ url: "/x", status: 404, body: {} }))).toBe(false);
    expect(shouldRetryAcrossRestart(3, new ApiError({ url: "/x", status: 500, body: {} }))).toBe(false);
  });

  it("waits on any 503 the server marked retryable, but leaves restart and reachability codes to their own surfaces", () => {
    // A busy read lane after a deploy (catalog_read_unavailable)...
    expect(
      isTransientCatalogError(
        new ApiError({ url: "/x", status: 503, body: { detail: { code: "resource_exhausted", retryable: true } } }),
      ),
    ).toBe(true);
    // ...a catalog error that escaped a route, and a request the server timed out: uncoded, retryable.
    expect(
      isTransientCatalogError(
        new ApiError({ url: "/x", status: 503, body: { detail: "Longhouse is busy.", retryable: true } }),
      ),
    ).toBe(true);
    expect(
      isTransientCatalogError(
        new ApiError({ url: "/x", status: 503, body: { detail: "Request timed out", reason: "request_timeout", retryable: true } }),
      ),
    ).toBe(true);
    expect(shouldRetryAcrossRestart(20, new ApiError({ url: "/x", status: 503, body: { detail: "Request timed out", retryable: true } }))).toBe(true);
    // Not marked retryable, or a restart/reachability answer: not a catalog wait.
    expect(isTransientCatalogError(new ApiError({ url: "/x", status: 503, body: { detail: "Request timed out" } }))).toBe(false);
    expect(
      isTransientCatalogError(new ApiError({ url: "/x", status: 503, body: { code: "runtime_restarting", retryable: true } })),
    ).toBe(false);
    expect(
      isTransientCatalogError(new ApiError({ url: "/x", status: 503, body: { code: "runtime_unreachable", retryable: true } })),
    ).toBe(false);
    expect(isTransientCatalogError(new ApiError({ url: "/x", status: 500, body: { detail: "x", retryable: true } }))).toBe(false);
  });
});
