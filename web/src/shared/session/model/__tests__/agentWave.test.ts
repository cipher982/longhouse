import { describe, expect, it } from "vitest";
import { advanceWave, hiddenWords, inLaunchOrder, pickRows, tailState, waitWords, type Worker } from "../agentWave";

const row = (key: string, over: Partial<Worker> = {}): Worker => ({ key, sessionId: key, title: `Worker ${key}`, depth: 0, status: "running", ...over });

describe("rows of a fan-out", () => {
  it("lists agents oldest first, each with the ones it started under it", () => {
    const at = (second: number) => new Date(second * 1_000).toISOString();
    const rows = [row("new", { startedAt: at(30) }), row("its-own", { startedAt: at(40), depth: 1 }), row("old", { startedAt: at(10) }), row("no-start")];
    expect(inLaunchOrder(rows).map((r) => r.key)).toEqual(["old", "new", "its-own", "no-start"]);
    // Started at one moment, they stay in the order they were launched.
    expect(inLaunchOrder([row("a", { startedAt: at(5) }), row("b", { startedAt: at(5) })]).map((r) => r.key)).toEqual(["a", "b"]);
  });

  it("keeps a row in its place while its agent works, and gives it to the next one when it is back", () => {
    const all = ["a", "b", "c", "d"].map((key) => row(key));
    expect(pickRows([], all, 2)).toEqual(["a", "b"]);
    const aIsBack = all.map((r) => (r.key === "a" ? { ...r, status: "done" as const } : r));
    expect(pickRows(["a", "b"], aIsBack, 2)).toEqual(["c", "b"]);
    // No one left to take it: it stays, and says it is back.
    expect(pickRows(["a", "b"], aIsBack.slice(0, 2), 2)).toEqual(["a", "b"]);
    expect(pickRows(["a", "b"], aIsBack.slice(1), 2)).toEqual(["b", "c"]);
    // With room for all, no one gives way.
    expect(pickRows(["a", "b"], aIsBack.slice(0, 3), 3)).toEqual(["a", "b", "c"]);
  });

  it("names what an agent waits on", () => {
    expect(waitWords({ shell: 1 })).toBe("waiting on a command");
    expect(waitWords({ timer: 1 })).toBe("waiting on a timer");
    expect(waitWords({ shell: 3 })).toBe("waiting on 3 commands");
    expect(waitWords({ shell: 1, timer: 1 })).toBe("waiting on 2 tasks");
    expect(waitWords({})).toBeNull();
  });
});

describe("a wave of agents", () => {
  const turn = Date.parse("2026-04-15T16:00:00Z");
  const started = (key: string, over: Partial<Worker> = {}) => row(key, { startedAt: "2026-04-15T16:01:00Z", ...over });
  const done = (key: string) => started(key, { status: "done" });

  it("begins with the first agent at work and keeps those that are back", () => {
    expect(advanceWave(null, [done("a")], turn, false).wave).toBeNull();
    const { wave, listed } = advanceWave(null, [done("a"), started("b")], turn, false);
    expect(listed.map((worker) => worker.key)).toEqual(["a", "b"]);
    expect(tailState(wave!, started("b"), false)).toEqual({ isOpen: true, isClosing: false });
    const after = advanceWave(wave, [done("a"), done("b")], turn, false);
    expect(after.listed).toHaveLength(2);
    expect(tailState(after.wave!, done("b"), true)).toEqual({ isOpen: true, isClosing: true });
    // Back before its tail had anything to show, it has no height for its answer.
    expect(tailState(after.wave!, done("b"), false)).toEqual({ isOpen: false, isClosing: false });
  });

  it("stays a crowd once it was one, and says how many it does not show", () => {
    const nine = Array.from({ length: 9 }, (_, i) => started(String(i)));
    const { wave, listed } = advanceWave(null, nine, turn, false);
    expect(wave!.rows).toHaveLength(6);
    expect(hiddenWords(wave!, listed)).toBe("3 more working");
    const two = advanceWave(wave, nine.map((worker, i) => (i < 7 ? { ...worker, status: "done" as const } : worker)), turn, false);
    expect(tailState(two.wave!, nine[8], true).isOpen).toBe(false);
    expect(hiddenWords(two.wave!, two.listed)).toBe("3 reported back");
  });

  it("is over once the parent rests, and the next agents start another", () => {
    const { wave } = advanceWave(null, [started("a")], turn, false);
    const rested = advanceWave(wave, [done("a")], turn, true);
    expect(rested.wave!.hasRested).toBe(true);
    const next = advanceWave(rested.wave, [row("a", { status: "done", startedAt: "2026-04-15T15:00:00Z" }), started("b")], turn, false);
    expect(next.listed.map((worker) => worker.key)).toEqual(["b"]);
  });
});
