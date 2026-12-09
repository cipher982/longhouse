import { describe, expect, it } from "vitest";

import { ApiError } from "@/shared/api/base";
import { isTransientSendFailure } from "../SessionChat";
import { autoRetryDelayMs } from "../inputOutboxStorage";

describe("isTransientSendFailure", () => {
  it("retries a send refused because the catalog is still starting", () => {
    const body = { detail: { code: "catalog_unavailable", message: "starting", retryable: true } };
    const error = new ApiError({ url: "/api/x", status: 503, body, retryAfterSeconds: 5 });
    expect(isTransientSendFailure(error, body.detail)).toBe(true);
    expect(isTransientSendFailure(error, { error_code: "storage_lane_busy" })).toBe(true);
  });

  it("still treats other structured answers as final", () => {
    const error = new ApiError({ url: "/api/x", status: 409, body: {} });
    expect(isTransientSendFailure(error, { error_code: "turn_ended" })).toBe(false);
  });

  it("re-sends when the server could not confirm it saved the message (a send in flight at a deploy's drain)", () => {
    const body = {
      detail: {
        error_code: "input_receipt_unknown",
        message: "Longhouse could not confirm this message was saved. Send it again; it will not be sent twice.",
        disposition: "unknown",
      },
    };
    const error = new ApiError({ url: "/api/sessions/s/input", status: 503, body });
    expect(isTransientSendFailure(error, body.detail)).toBe(true);
  });
});

describe("automatic re-send", () => {
  it("re-sends an uncoded retryable 503 (a catalog error that escaped a route)", () => {
    const body = { detail: "Longhouse is catching up. Try again in a moment.", retryable: true, outcome_unknown: true };
    const error = new ApiError({ url: "/api/sessions/s/input", status: 503, body, retryAfterSeconds: 5 });
    expect(isTransientSendFailure(error, null)).toBe(true);
  });

  it("keeps waiting for about three minutes while Longhouse answers wait, and 30 s for a dropped network", () => {
    const ladder = (serverSaidWait: boolean) => {
      const delays: number[] = [];
      for (let attempt = 0; ; attempt += 1) {
        const delay = autoRetryDelayMs(attempt, serverSaidWait);
        if (delay === null) return delays;
        delays.push(delay);
      }
    };
    expect(ladder(false)).toEqual([1_000, 2_000, 4_000, 8_000, 15_000]);
    const delays = ladder(true);
    expect(delays.slice(0, 5)).toEqual([1_000, 2_000, 4_000, 8_000, 15_000]);
    const total = delays.reduce((sum, delay) => sum + delay, 0);
    expect(total).toBeGreaterThanOrEqual(150_000);
    expect(total).toBeLessThanOrEqual(240_000);
    expect(Math.max(...delays)).toBe(15_000);
  });
});
