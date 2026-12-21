import { describe, expect, it } from "vitest";
import { stackSteps } from "../stackSteps";
import type { TranscriptItem } from "../types";

const thought = (id: string, body = `Thinking ${id}`): TranscriptItem => ({ id, kind: "reasoning", body });
const tool = (id: string, extra: Partial<TranscriptItem> = {}): TranscriptItem => ({ id, kind: "tool", title: "Bash", status: "done", ...extra });
const prose = (id: string): TranscriptItem => ({ id, kind: "message", role: "assistant", body: id });
const ids = (items: TranscriptItem[]) => items.map((item) => item.id);

describe("stackSteps", () => {
  const closed = [prose("p0"), thought("r1"), tool("t1"), thought("r2"), tool("t2", { status: "exit 1" }), prose("p1")];

  it("stacks a finished run and keeps every message", () => {
    const { items } = stackSteps(closed, null);
    expect(ids(items)).toEqual(["p0", "steps:r1", "p1"]);
    expect(items[1]).toMatchObject({ title: "2 actions", subtitle: "Thinking r2", status: "1 failed" });
    expect(ids(items[1].steps!)).toEqual(["r1", "t1", "r2", "t2"]);
  });

  it("is one row from the first call, running or not", () => {
    expect(ids(stackSteps([prose("p0"), tool("t1", { status: "running" })], null).items)).toEqual(["p0", "steps:t1"]);
    const grown = stackSteps([prose("p0"), tool("t1"), thought("r1"), tool("t2", { status: "running" })], null).items;
    expect(ids(grown)).toEqual(["p0", "steps:t1"]);
    expect(grown[1]).toMatchObject({ title: "2 actions", status: "1 running" });
    // The dock names only the state, so the row says which call runs and what it prints.
    const live = stackSteps([thought("r1"), tool("t1", { status: "running", toolIntent: "Run the tests", output: "ok 1" }), thought("r2")], null).items;
    expect(live[0]).toMatchObject({ subtitle: "Run the tests", output: "ok 1" });
    expect(stackSteps([tool("t1", { toolIntent: "Run the tests", output: "ok 1" })], null).items[0].output).toBeUndefined();
  });

  it("says what a group of calls did and unpacks its calls directly into steps", () => {
    const group = {
      id: "a1",
      kind: "activityGroup",
      title: "Read 2 files",
      subtitle: "2",
      calls: [
        { id: "tool:1", title: "Read", subtitle: "a.ts", status: "done" },
        { id: "tool:2", title: "Read", subtitle: "b.ts", status: "done" },
      ],
    };
    const stacked = stackSteps([prose("p0"), group, prose("p1")], null).items[1];
    expect(stacked).toMatchObject({ title: "2 actions", subtitle: "Read 2 files" });
    expect(stacked.steps).toHaveLength(2);
    expect(stacked.steps?.map((s) => [s.kind, s.id, s.subtitle])).toEqual([
      ["tool", "tool:1", "a.ts"],
      ["tool", "tool:2", "b.ts"],
    ]);
  });

  it("leaves a question alone", () => {
    expect(ids(stackSteps([tool("t1"), { id: "q", kind: "question" }, tool("t2")], null).items)).toEqual(["steps:t1", "q", "steps:t2"]);
  });

  it("counts up in place and stacks older history apart while the reader is away", () => {
    const live = [tool("t1"), tool("t2")];
    const before = stackSteps(live, null);
    const after = stackSteps([tool("o1"), ...live, thought("r4"), tool("t4")], before.layout);
    expect(ids(after.items)).toEqual(["steps:o1", "steps:t1"]);
    expect(after.items[1].title).toBe("3 actions");
  });

});
