import { act, renderHook } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { useTurnSeek } from "../useTurnSeek";

const nextFrame = () =>
  act(async () => {
    await new Promise((resolve) => window.requestAnimationFrame(() => resolve(null)));
  });

describe("useTurnSeek", () => {
  it("scrolls at once when the turn's row is already on the page", () => {
    const scrollToTurn = vi.fn(() => true);
    const reachEvent = vi.fn();
    const { result } = renderHook(() => useTurnSeek({ events: [], reachEvent, scrollToTurn }));
    act(() => result.current.seek("u1"));
    expect(scrollToTurn).toHaveBeenCalledWith("u1");
    expect(reachEvent).not.toHaveBeenCalled();
    expect(result.current.seeking).toBeNull();
  });

  it("loads back to the row once, then scrolls and lets go of it", async () => {
    let rowExists = false;
    const scrollToTurn = vi.fn(() => rowExists);
    const reachEvent = vi.fn(async () => true);
    const { result, rerender } = renderHook(
      ({ events }: { events: { id: string }[] }) => useTurnSeek({ events, reachEvent, scrollToTurn }),
      { initialProps: { events: [{ id: "u9" }] } },
    );

    await act(async () => result.current.seek("u1"));
    expect(result.current.seeking).toBe("u1");

    rowExists = true;
    rerender({ events: [{ id: "u1" }, { id: "u9" }] });
    await nextFrame();
    expect(scrollToTurn).toHaveBeenLastCalledWith("u1");
    expect(result.current.seeking).toBeNull();
    expect(reachEvent).toHaveBeenCalledTimes(1);
    expect(reachEvent).toHaveBeenCalledWith("u1");
  });

  it.each([
    ["the session does not have the row", async () => false],
    ["the read fails", async () => Promise.reject(new Error("offline"))],
  ])("gives up when %s", async (_why, reachEvent) => {
    const { result } = renderHook(() => useTurnSeek({ events: [{ id: "u9" }], reachEvent, scrollToTurn: () => false }));
    await act(async () => result.current.seek("gone"));
    expect(result.current.seeking).toBeNull();
  });
});
