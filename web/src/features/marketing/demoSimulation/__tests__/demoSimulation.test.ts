import { describe, expect, it } from "vitest";
import { buildTimelineModel } from "@/shared/session/model";
import {
  DEMO_RECIPES,
  demoRecipeIndex,
  demoStoryToProjection,
  generateDemoStory,
  resolveDemoSeed,
} from "..";

describe("procedural demo stories", () => {
  it("is byte-stable and independent of global Math.random", () => {
    const before = Math.random;
    Math.random = () => { throw new Error("demo simulation must not use Math.random"); };
    try {
      const left = generateDemoStory("stable-seed", 17);
      const right = generateDemoStory("stable-seed", 17);
      expect(JSON.stringify(left)).toBe(JSON.stringify(right));
    } finally {
      Math.random = before;
    }
  });

  it("covers every recipe before repeating and never repeats adjacent stories", () => {
    for (const seed of ["alpha", "beta", "gamma", "42"]) {
      const firstPass = Array.from(
        { length: DEMO_RECIPES.length },
        (_, ordinal) => demoRecipeIndex(seed, ordinal, DEMO_RECIPES.length),
      );
      expect(new Set(firstPass).size).toBe(DEMO_RECIPES.length);
      for (let ordinal = 1; ordinal < DEMO_RECIPES.length * 4; ordinal += 1) {
        expect(demoRecipeIndex(seed, ordinal, DEMO_RECIPES.length))
          .not.toBe(demoRecipeIndex(seed, ordinal - 1, DEMO_RECIPES.length));
      }
    }
  });

  // Some hundred thousand checks, asserted once: an expect() for each took most
  // of the timeout, and a busy CI runner ran past it.
  it("satisfies event and terminal invariants across 1,000 stories", () => {
    const broken: string[] = [];
    for (let ordinal = 0; ordinal < 1_000; ordinal += 1) {
      const check = (holds: boolean, rule: string) => {
        if (!holds) broken.push(`story ${ordinal}: ${rule}`);
      };
      const story = generateDemoStory(`property-${ordinal % 37}`, ordinal);
      const ids = new Set<string>();
      const started = new Set<string>();
      let previousTime = -1;
      let sawPassingTest = false;

      for (const event of story.events) {
        check(event.t >= previousTime, "events are in time order");
        check(!ids.has(event.id), "event ids are unique");
        ids.add(event.id);
        previousTime = event.t;
        if (event.type === "tool_started") started.add(event.callId);
        if (event.type === "tool_result") check(started.has(event.callId), "a tool result follows its start");
        if (event.type === "test_result" && event.passed) sawPassingTest = true;
        if (event.type === "completed") check(sawPassingTest, "completion follows a passing test");
      }

      const { timeline } = story;
      expect(timeline.meta).toMatchObject({
        cols: 64,
        rows: 14,
        prompt: story.prompt,
        promptIdleSec: 0,
        promptTypedSec: 0.2,
      });
      check(timeline.states.length > 0, "the timeline has states");
      check(timeline.states[0]?.t === 0, "the first state is at zero");
      for (let index = 0; index < timeline.states.length; index += 1) {
        const state = timeline.states[index];
        check(state.rows.length === 14, "a state has 14 rows");
        check(index === 0 || state.t >= timeline.states[index - 1].t, "states are in time order");
        for (const rowIndex of state.rows) {
          check(rowIndex >= 0 && rowIndex < timeline.rowPool.length, "a row is in the pool");
          const width = timeline.rowPool[rowIndex]?.reduce((sum, run) => sum + run.n, 0);
          check(width !== undefined && width <= 64, "a row is at most 64 columns");
        }
      }
    }
    expect(broken.slice(0, 10)).toEqual([]);
  }, 30_000);

  it("includes a visible failed test followed by a passing retry", () => {
    const retryOrdinal = Array.from({ length: DEMO_RECIPES.length }, (_, ordinal) => ordinal)
      .find((ordinal) => generateDemoStory("retry-proof", ordinal).recipeId === "retry-backoff");
    expect(retryOrdinal).toBeDefined();
    const results = generateDemoStory("retry-proof", retryOrdinal!).events
      .filter((event) => event.type === "test_result");
    expect(results.map((event) => event.type === "test_result" && event.passed)).toEqual([false, true]);
  });

  it("adapts tool calls into the existing Longhouse timeline projection", () => {
    const story = generateDemoStory("projection", 0);
    const model = buildTimelineModel(demoStoryToProjection(story).items);
    expect(model.items.some((item) => item.kind === "message" && item.event.role === "user")).toBe(true);
    expect(model.toolItems.length).toBeGreaterThanOrEqual(3);
    expect(model.toolItems.every((interaction) => interaction.pairing === "id")).toBe(true);
    expect(model.items.some((item) => item.kind === "message" && item.event.content_text === story.events.find((event) => event.type === "completed")?.summary)).toBe(true);
  });
});

describe("demo seed resolution", () => {
  it("prefers demoSeed input over persisted state", () => {
    const storage = {
      getItem: () => "stored",
      setItem: () => undefined,
    };
    expect(resolveDemoSeed(" qa-seed ", storage)).toBe("qa-seed");
  });

  it("reuses persisted state and tolerates privacy-mode storage failures", () => {
    expect(resolveDemoSeed(null, {
      getItem: () => "persisted",
      setItem: () => undefined,
    })).toBe("persisted");
    expect(() => resolveDemoSeed(null, {
      getItem: () => { throw new Error("blocked"); },
      setItem: () => { throw new Error("blocked"); },
    })).not.toThrow();
  });
});
