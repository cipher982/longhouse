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
    expect(items[1]).toMatchObject({ title: "2 steps", subtitle: "Thinking r2", status: "1 failed" });
    expect(ids(items[1].steps!)).toEqual(["r1", "t1", "r2", "t2"]);
  });

  it("keeps the newest steps of the run in progress in view", () => {
    const { items } = stackSteps([prose("p0"), thought("r1"), tool("t1"), thought("r2"), tool("t2"), tool("t3")], null);
    expect(ids(items)).toEqual(["p0", "steps:r1", "t2", "t3"]);
  });

  it("leaves questions, running calls, workers and single steps alone", () => {
    const rows = [
      { id: "q", kind: "question" },
      tool("t1", { status: "running" }),
      tool("t2", { subagents: [{ sessionId: "s", label: "w", toolCalls: 1 }] }),
      thought("r1"),
    ];
    expect(ids(stackSteps(rows, null).items)).toEqual(["q", "t1", "t2", "r1"]);
  });

  it("stacks a call left running once a message follows it", () => {
    const { items } = stackSteps([thought("r1"), tool("t1", { status: "running" }), thought("r2"), prose("p1")], null);
    expect(ids(items)).toEqual(["steps:r1", "p1"]);
    expect(items[0].status).toBe("1 running");
  });

  it("folds and unfolds nothing on screen while the reader is away from the bottom", () => {
    const live = [prose("p0"), thought("r1"), tool("t1"), thought("r2"), tool("t2"), tool("t3")];
    const before = stackSteps(live, null);
    // The run grows and then closes; older history arrives above.
    const grown = [thought("o1"), tool("o2"), tool("o3"), ...live, thought("r4"), tool("t4"), tool("t5"), prose("p1")];
    const after = stackSteps(grown, before.layout);
    expect(ids(after.items)).toEqual(["steps:o1", "p0", "steps:r1", "t2", "t3", "r4", "t4", "t5", "p1"]);
    // Back at the bottom the run stacks.
    expect(ids(stackSteps(grown, null).items)).toEqual(["steps:o1", "p0", "steps:r1", "p1"]);
  });

  it("does not grow a stack at its front while reading", () => {
    const window = [tool("t1"), tool("t2"), tool("t3"), prose("p1")];
    const before = stackSteps(window, null);
    const after = stackSteps([tool("o1"), tool("o2"), tool("o3"), ...window], before.layout);
    expect(ids(after.items)).toEqual(["steps:o1", "steps:t1", "p1"]);
  });
});
