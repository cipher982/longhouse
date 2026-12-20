import { fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { HANDOFF, HERO_CHAPTERS, HERO_POSTER_SEC, HERO_SESSIONS, HERO_TIMING, HERO_DURATION_SEC, heroFrame } from "@longhouse/video/demo";
import { HeroDemo } from "../HeroDemo";

class MockIntersectionObserver {
  observe = vi.fn();
  disconnect = vi.fn();
}

function setReducedMotion(matches: boolean) {
  vi.stubGlobal(
    "matchMedia",
    vi.fn(() => ({
      matches,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    })),
  );
}

describe("HeroDemo", () => {
  beforeEach(() => {
    setReducedMotion(false);
    vi.stubGlobal("IntersectionObserver", MockIntersectionObserver);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("starts with Claude selected in the phone list, with all three real terminals", () => {
    const { container } = render(<HeroDemo aria-label="Longhouse demo" />);
    for (const [index, chapter] of HERO_CHAPTERS.entries()) {
      expect(screen.getByRole("button", { name: chapter.caption })).toHaveAttribute("aria-pressed", String(index === 0));
    }
    expect(container.querySelectorAll(".hero-demo-terminal")).toHaveLength(3);
    expect(container.querySelector(".hero-stage-terminal")).toHaveAttribute("data-agent", "claude");
  });

  it("can pause and switch to the pasted prompt on another machine", () => {
    const { container } = render(<HeroDemo aria-label="Longhouse demo" />);
    fireEvent.click(screen.getByRole("button", { name: "Pause recording" }));
    fireEvent.click(screen.getByRole("button", { name: "Codex on devbox" }));
    expect(container.querySelector(".hero-stage-terminal")).toHaveAttribute("data-agent", "codex");
    expect(container.querySelector(".hero-phone-user")).toHaveTextContent(HERO_CHAPTERS[1].prompt);
    expect(screen.getByRole("button", { name: "Play recording" })).toBeInTheDocument();
  });

  it("freezes on a labeled send and allows switching under reduced motion", () => {
    setReducedMotion(true);
    const { container } = render(<HeroDemo aria-label="Longhouse demo" />);
    expect(container.querySelector(".hero-phone-user")).toHaveTextContent(HANDOFF.prompt);
    expect(screen.queryByRole("button", { name: "Pause recording" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "OpenCode on homelab" }));
    expect(container.querySelector(".hero-phone-user")).toHaveTextContent(HERO_CHAPTERS[2].prompt);
  });
});

describe("phone to terminal playback", () => {
  it.each(HERO_CHAPTERS)("shows the actual $id prompt before its reply", chapter => {
    const { timeline } = chapter.session;
    const frame = (sec: number) => heroFrame(chapter.startSec + sec);
    expect(frame(HERO_TIMING.sendSec - 0.01).replaySec).toBe(chapter.hold);
    for (const sec of [HERO_TIMING.landSec + 0.01, HERO_POSTER_SEC, HERO_TIMING.playSec - 0.01]) {
      const state = frame(sec);
      expect(state.replaySec).toBe(chapter.pasted);
      const grid = timeline.states.filter(s => s.t <= state.replaySec).at(-1)!;
      const screenText = grid.rows.flatMap(i => timeline.rowPool[i].map(run => run.text)).join("");
      expect(screenText.replace(/\s/g, "")).toContain(chapter.prompt.replace(/\s/g, ""));
      expect(state.reply).toHaveLength(0);
    }
    expect(frame(HERO_TIMING.finishSec + 0.01).done).toBe(true);
    expect(frame(HERO_TIMING.chapterSec - 0.01).list).toBe(1);
  });

  it("loops directly back to the opening list", () => {
    expect(heroFrame(HERO_DURATION_SEC)).toEqual(heroFrame(0));
  });
});

describe("hero story data", () => {
  it("tells one story: titles are the prompts the recordings received", () => {
    const [claude, codex, opencode] = HERO_SESSIONS;
    expect(claude.title).toBe(claude.timeline.meta.prompt);
    expect(codex.title).toBe(codex.timeline.meta.prompt);
    expect(opencode.title).toBe(opencode.timeline.meta.prompt);
    expect(new Set(HERO_SESSIONS.map((s) => s.title)).size).toBe(HERO_SESSIONS.length);
  });

  it("sends a genuine follow-up, not the instruction the session already finished", () => {
    expect(HANDOFF.prompt).not.toBe(HERO_SESSIONS[0].title);
    expect(HANDOFF.holdSec).toBeLessThan(HANDOFF.replayStartSec);
    const shown = HANDOFF.reply.map((item) => item.shownSec);
    expect(shown).toEqual([...shown].sort((a, b) => a - b));
    expect(shown.at(-1)).toBeLessThanOrEqual(HANDOFF.replayEndSec);
  });
});
