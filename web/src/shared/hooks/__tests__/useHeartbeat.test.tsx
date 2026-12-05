import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AMBIENT_BLUR_GRACE_MS, resetWindowActivityForTests } from "../useWindowActivity";
import { BEAT_MS, useHeartbeat } from "../useHeartbeat";

const root = () => document.documentElement.dataset;

describe("useHeartbeat", () => {
  let focused = true;
  let reduceMotion = false;
  const originalMatchMedia = window.matchMedia;

  beforeEach(() => {
    vi.useFakeTimers();
    focused = true;
    reduceMotion = false;
    Object.defineProperty(document, "hidden", { configurable: true, get: () => false });
    vi.spyOn(document, "hasFocus").mockImplementation(() => focused);
    window.matchMedia = ((query: string) => ({
      matches: query.includes("reduce") && reduceMotion,
      media: query,
      addEventListener: () => {},
      removeEventListener: () => {},
    })) as unknown as typeof window.matchMedia;
    resetWindowActivityForTests();
  });

  afterEach(() => {
    resetWindowActivityForTests();
    window.matchMedia = originalMatchMedia;
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it("beats only while something shows work, and clears when the last one stops", () => {
    expect(root().beat).toBeUndefined();

    const idle = renderHook(() => useHeartbeat(false));
    act(() => vi.advanceTimersByTime(BEAT_MS * 3));
    expect(root().beat).toBeUndefined();

    const first = renderHook(() => useHeartbeat(true));
    const second = renderHook(() => useHeartbeat(true));
    expect(root().beat).toBe("0");
    expect(root().pulse).toBe("lit");

    act(() => vi.advanceTimersByTime(BEAT_MS));
    expect(root().beat).toBe("1");
    expect(root().pulse).toBe("dim");

    first.unmount();
    act(() => vi.advanceTimersByTime(BEAT_MS));
    expect(root().beat).toBe("2");

    second.unmount();
    expect(root().beat).toBeUndefined();
    expect(root().pulse).toBeUndefined();
    expect(vi.getTimerCount()).toBe(0);
    idle.unmount();

    // A later run starts lit again, not wherever the last one stopped.
    const again = renderHook(() => useHeartbeat(true));
    expect(root().beat).toBe("0");
    expect(root().pulse).toBe("lit");
    again.unmount();
  });

  it("holds the steady state while the window is ambient and resumes on focus", () => {
    const hook = renderHook(() => useHeartbeat(true));
    expect(root().beat).toBeDefined();

    act(() => {
      focused = false;
      window.dispatchEvent(new Event("blur"));
      vi.advanceTimersByTime(AMBIENT_BLUR_GRACE_MS);
    });
    expect(root().beat).toBeUndefined();

    act(() => {
      focused = true;
      window.dispatchEvent(new Event("focus"));
    });
    expect(root().beat).toBeDefined();
    hook.unmount();
  });

  it("never starts under reduced motion", () => {
    reduceMotion = true;
    const hook = renderHook(() => useHeartbeat(true));
    act(() => vi.advanceTimersByTime(BEAT_MS * 3));
    expect(root().beat).toBeUndefined();
    hook.unmount();
  });
});
