import { act, renderHook } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { useVisibleUsage } from "../useVisibleUsage";

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  delete window.__FUNNEL_USAGE__;
});

it("sends only the action once per visible session, even after a tab switch", () => {
  const sendBeacon = vi.fn().mockReturnValue(true);
  vi.stubGlobal("navigator", { sendBeacon });
  window.__FUNNEL_USAGE__ = true;
  const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
  const { rerender } = renderHook((key: string) => useVisibleUsage("open_helm", key), { initialProps: "private" });
  expect(sendBeacon).not.toHaveBeenCalled();
  visibility.mockReturnValue("visible");
  act(() => { document.dispatchEvent(new Event("visibilitychange")); });
  rerender("private");
  expect(sendBeacon).toHaveBeenCalledTimes(1);
  expect(sendBeacon).toHaveBeenCalledWith(expect.stringMatching(/\/telemetry\/usage$/), expect.any(Blob));
  expect(sendBeacon.mock.calls[0][1].size).toBe(JSON.stringify("open_helm").length);
  rerender("second");
  expect(sendBeacon).toHaveBeenCalledTimes(2);
});

it("leaves self-hosted and earlier consent clients silent", () => {
  const sendBeacon = vi.fn();
  vi.stubGlobal("navigator", { sendBeacon });
  renderHook(() => useVisibleUsage("setup_view", "setup"));
  expect(sendBeacon).not.toHaveBeenCalled();
});
