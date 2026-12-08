import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  localSendPreviews,
  rememberSendPreviews,
  resetSendPreviewsForTest,
  sendPreviewUrls,
} from "../sendPreviews";

describe("send previews", () => {
  let counter = 0;
  const revoked: string[] = [];
  beforeEach(() => {
    counter = 0;
    revoked.length = 0;
    vi.spyOn(URL, "createObjectURL").mockImplementation(() => `blob:${++counter}`);
    vi.spyOn(URL, "revokeObjectURL").mockImplementation((url) => void revoked.push(url));
    resetSendPreviewsForTest();
    revoked.length = 0;
  });
  afterEach(() => {
    vi.restoreAllMocks();
  });

  const blob = () => new Blob(["x"], { type: "image/png" });

  it("uses this page's bytes first, then the URL the receipt lists", () => {
    rememberSendPreviews("web-a", [blob()]);
    expect(sendPreviewUrls("web-a", ["/u/0?mt=t", "/u/1?mt=t"])).toEqual(["blob:1", "/u/1?mt=t"]);
    expect(sendPreviewUrls("web-b", ["/u/0?mt=t"])).toEqual(["/u/0?mt=t"]);
    expect(sendPreviewUrls("web-c", [null])).toEqual([null]);
  });

  it("remembers a send once", () => {
    rememberSendPreviews("web-a", [blob()]);
    rememberSendPreviews("web-a", [blob()]);
    expect(localSendPreviews("web-a")).toEqual(["blob:1"]);
  });

  it("frees the oldest send's bytes past its cap", () => {
    for (let i = 0; i < 13; i += 1) rememberSendPreviews(`web-${i}`, [blob()]);
    expect(localSendPreviews("web-0")).toBeNull();
    expect(revoked).toEqual(["blob:1"]);
    expect(localSendPreviews("web-12")).toEqual(["blob:13"]);
  });
});
