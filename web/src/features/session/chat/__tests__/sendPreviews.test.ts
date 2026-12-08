import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  localSendPreviews,
  rememberSendPreviews,
  resetSendPreviewsForTest,
  sendPreviewUrls,
  serverSendPreviewUrl,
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

  it("uses this page's bytes first, then the server's copy", () => {
    rememberSendPreviews("web-a", [blob()]);
    expect(sendPreviewUrls("s1", "web-a", 2)).toEqual(["blob:1", "/api/sessions/s1/input-attachments/web-a/1"]);
    expect(sendPreviewUrls("s1", "web-b", 1)).toEqual(["/api/sessions/s1/input-attachments/web-b/0"]);
  });

  it("remembers a send once", () => {
    rememberSendPreviews("web-a", [blob()]);
    rememberSendPreviews("web-a", [blob()]);
    expect(localSendPreviews("web-a")).toEqual(["blob:1"]);
  });

  it("has no server URL for an id the server cannot address", () => {
    expect(serverSendPreviewUrl("s1", "bad id/../x", 0)).toBeNull();
    expect(serverSendPreviewUrl("s1", null, 0)).toBeNull();
  });

  it("frees the oldest send's bytes past its cap", () => {
    for (let i = 0; i < 13; i += 1) rememberSendPreviews(`web-${i}`, [blob()]);
    expect(localSendPreviews("web-0")).toBeNull();
    expect(revoked).toEqual(["blob:1"]);
    expect(localSendPreviews("web-12")).toEqual(["blob:13"]);
  });
});
