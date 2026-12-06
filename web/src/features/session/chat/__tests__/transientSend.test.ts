import { describe, expect, it } from "vitest";

import { ApiError } from "@/shared/api/base";
import { isTransientSendFailure } from "../SessionChat";

describe("isTransientSendFailure", () => {
  it("retries a send refused because the catalog is still starting", () => {
    const body = { detail: { code: "catalog_unavailable", message: "starting", retryable: true } };
    const error = new ApiError({ url: "/api/x", status: 503, body, retryAfterSeconds: 5 });
    expect(isTransientSendFailure(error, body.detail)).toBe(true);
    expect(isTransientSendFailure(error, { error_code: "storage_lane_busy" })).toBe(true);
  });

  it("still treats other structured answers as final", () => {
    const error = new ApiError({ url: "/api/x", status: 409, body: {} });
    expect(isTransientSendFailure(error, { error_code: "input_receipt_unknown" })).toBe(false);
  });
});
