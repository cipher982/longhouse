import { act, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SampleArchive } from "../SampleArchive";
import { trackAcquisitionEvent } from "../../analytics";

vi.mock("../../analytics", () => ({ trackAcquisitionEvent: vi.fn() }));

describe("Sample archive", () => {
  let setVisibility: (ratio: number) => void;
  let motion: EventTarget & { matches: boolean };

  beforeEach(() => {
    vi.useFakeTimers();
    motion = Object.assign(new EventTarget(), { matches: false });
    vi.stubGlobal("matchMedia", () => motion);
    vi.stubGlobal("IntersectionObserver", class {
      constructor(callback: (entries: { intersectionRatio: number }[]) => void) {
        setVisibility = (ratio) => act(() => callback([{ intersectionRatio: ratio }]));
      }
      observe = vi.fn();
      disconnect = vi.fn();
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.clearAllMocks();
  });

  function advance(ms: number) {
    act(() => { vi.advanceTimersByTime(ms); });
  }

  it("shows a complete search before playback without presenting controls", () => {
    const { container } = render(<SampleArchive />);
    expect(screen.getByRole("img", { name: /example search for flaky/i })).toBeVisible();
    expect(container.querySelector("button, input, details, a")).toBeNull();
    expect(container.querySelectorAll("mark")).toHaveLength(3);
    expect(container.querySelectorAll("li svg")).toHaveLength(3);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("filters while typing, holds each result for 500 ms, and loops without logging visitor actions", () => {
    const { container, unmount } = render(<SampleArchive />);
    const query = () => container.querySelector(".sample-query")?.textContent;
    setVisibility(1);
    expect(query()).toBe("f");
    expect(screen.getByText("7 matches")).toBeVisible();
    advance(140);
    expect(query()).toBe("fl");
    expect(screen.getByText("4 matches")).toBeVisible();
    for (const [word, duration, next, providers] of [
      ["flaky", 380, "c", ["Claude Code", "Codex", "Cursor"]],
      ["cart.ts", 710, "g", ["OpenCode", "Claude Code", "Pi"]],
      ["git bisect", 970, "f", ["Codex", "Antigravity", "Oh My Pi"]],
    ] as const) {
      advance(duration);
      expect(query()).toBe(word);
      expect(Array.from(container.querySelectorAll("mark"), (el) => el.textContent)).toEqual([word, word, word]);
      expect(Array.from(container.querySelectorAll("li b"), (el) => el.textContent)).toEqual(providers);
      advance(499);
      expect(query()).toBe(word);
      advance(1);
      expect(query()).toBe(next);
    }
    expect(trackAcquisitionEvent).not.toHaveBeenCalled();
    unmount();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("stops offscreen and restores the still search when motion is reduced", () => {
    const { container } = render(<SampleArchive />);
    setVisibility(1);
    advance(1730);
    expect(container.querySelector(".sample-query")).toHaveTextContent("cart.ts");
    setVisibility(0);
    expect(vi.getTimerCount()).toBe(0);
    setVisibility(1);
    motion.matches = true;
    act(() => { motion.dispatchEvent(new Event("change")); });
    expect(container.querySelector(".sample-query")).toHaveTextContent("flaky");
    expect(vi.getTimerCount()).toBe(0);
  });
});
