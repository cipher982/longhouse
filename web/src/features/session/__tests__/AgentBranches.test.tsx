import { fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { TestRouter } from "@/shared/test/test-utils";
import { AgentBranches } from "../AgentBranches";
import type { AgentTail } from "@/shared/session/model/agentTail";
import type { Worker } from "@/shared/session/model/agentWave";

const tails = vi.hoisted(() => ({ of: {} as Record<string, unknown>, followed: new Set<string>() }));
vi.mock("../useAgentTail", () => ({
  useAgentTail: (sessionId: string) => {
    tails.followed.add(sessionId);
    return tails.of[sessionId] ?? { said: null, calls: [], report: null };
  },
}));

const TURN = Date.now() - 60_000;
const agent = (key: string, over: Partial<Worker> = {}): Worker => ({
  key, sessionId: key, title: `Agent ${key}`, depth: 0, status: "running", startedAt: new Date(TURN + 1_000).toISOString(), ...over,
});
const back = (key: string, over: Partial<Worker> = {}) => agent(key, { status: "done", durationMs: 30_000, ...over });
const tail = (thought: string, report: string | null = null): AgentTail => ({
  said: { key: thought, kind: "thought", title: null, text: thought },
  calls: [],
  report: report ? { key: report, kind: "report", title: null, text: report } : null,
});
const list = (workers: Worker[], isAtRest = false) => (
  <TestRouter>
    <div className="timeline-pane__rows"><AgentBranches workers={workers} turnStartMs={TURN} isAtRest={isAtRest} stoppedAtMs={null} /></div>
  </TestRouter>
);
const rows = () => screen.queryAllByTestId("subagent-row");

describe("the branches of a turn's agents", () => {
  beforeEach(() => {
    tails.of = {};
    tails.followed.clear();
    // jsdom lays nothing out: each row stands 30 px, so a list has height to give back.
    vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockImplementation(function (this: HTMLElement) {
      if (this.tagName === "UL") return parseFloat(this.style.height || this.style.minHeight) || 30 * this.children.length;
      return this.tagName === "LI" ? 30 : 0;
    });
    vi.spyOn(HTMLElement.prototype, "offsetTop", "get").mockImplementation(function (this: HTMLElement) {
      return this.tagName === "LI" ? 30 * [...this.parentElement!.children].indexOf(this) : 0;
    });
  });
  afterEach(() => vi.restoreAllMocks());

  it("shows what up to three agents think and do, and its state in words", () => {
    tails.of = { a: tail("Checking the parser."), b: tail("Counting misses.") };
    render(list([agent("a", { calls: 3, waitingOn: { shell: 1 } }), agent("b", { waitingOn: { timer: 1 } }), agent("c")]));
    const [a, b, c] = rows();
    expect(within(a).getByTestId("subagent-tail")).toHaveTextContent("Checking the parser.");
    expect(a).toHaveTextContent("waiting on a command");
    expect(a).toHaveTextContent("3 calls");
    // Its own command runs on, so it works; a timer is only a wait.
    expect(a).toHaveAttribute("data-state", "working");
    expect(b).toHaveAttribute("data-state", "waiting");
    expect(c).toHaveAttribute("data-state", "starting");
  });

  it("says what the provider reports of an agent whose transcript has not arrived", () => {
    render(list([agent("a", { sessionId: null, step: "Audit the routes" })]));
    expect(rows()[0]).toHaveTextContent("Audit the routes");
    expect(rows()[0].querySelector("a")).toBeNull();
  });

  it("gives a crowd one line each, and follows only the rows it shows", () => {
    tails.of = { "0": tail("Looking at part 0.") };
    render(list(Array.from({ length: 9 }, (_, i) => agent(String(i)))));
    expect(rows()).toHaveLength(6);
    expect(screen.queryByTestId("subagent-tail")).toBeNull();
    expect(rows()[0]).toHaveTextContent("Looking at part 0.");
    expect(tails.followed.size).toBe(6);
    fireEvent.click(screen.getByRole("button", { name: "3 more working" }));
    expect(rows()).toHaveLength(9);
    expect(tails.followed.size).toBeLessThanOrEqual(7);
  });

  it("shows the answer of one that is back beside those still at work", () => {
    tails.of = { a: tail("Checking.", "Both cases pass.") };
    const view = render(list([agent("a"), agent("b")]));
    view.rerender(list([back("a"), agent("b")]));
    expect(rows()[0]).toHaveTextContent("reported back");
    expect(within(rows()[0]).getByTestId("subagent-tail")).toHaveTextContent("Both cases pass.");
  });

  it("says the answer of one that is back before its tail showed anything in its line", () => {
    const view = render(list([agent("a"), agent("b")]));
    tails.of = { a: tail("Checking.", "Both cases pass.") };
    view.rerender(list([back("a"), agent("b")]));
    expect(within(rows()[0]).queryByTestId("subagent-tail")).toBeNull();
    expect(rows()[0].querySelector(".tl-branch__step")).toHaveTextContent("Both cases pass.");
    // Put to work again, it opens as any other.
    view.rerender(list([agent("a"), agent("b")]));
    expect(within(rows()[0]).getByTestId("subagent-tail")).toHaveTextContent("Checking.");
  });

  it("says the answer in the line of one that was put back to work and is back before its next tail drew", () => {
    const a = () => rows().find((row) => row.dataset.key === "a")!;
    tails.of = { a: tail("Checking.", "One case fails.") };
    const view = render(list([agent("a"), agent("b")]));
    // The page needs the room of its tail, and takes it.
    view.rerender(list([back("a"), agent("b"), agent("c")]));
    expect(within(a()).queryByTestId("subagent-tail")).toBeNull();
    tails.of = {};
    view.rerender(list([agent("a"), agent("b"), agent("c")]));
    tails.of = { a: tail("Checking.", "Both cases pass.") };
    view.rerender(list([back("a"), agent("b"), agent("c")]));
    expect(within(a()).queryByTestId("subagent-tail")).toBeNull();
    expect(a().querySelector(".tl-branch__step")).toHaveTextContent("Both cases pass.");
  });

  it("lists nobody when no agent has worked since the page opened, nor one from an earlier turn", () => {
    const view = render(list([back("a")]));
    expect(rows()).toHaveLength(0);
    view.rerender(list([back("old", { startedAt: new Date(TURN - 60_000).toISOString() }), agent("b")]));
    expect(rows().map((row) => row.dataset.key)).toEqual(["b"]);
  });

  it("takes the list from the reader once the agent that started them rests, and starts the next one afresh", () => {
    const view = render(list([agent("a")]));
    view.rerender(list([back("a")]));
    expect(screen.getByTestId("subagent-rows")).not.toHaveAttribute("aria-hidden");
    view.rerender(list([back("a")], true));
    expect(screen.queryByTestId("subagent-rows")?.getAttribute("aria-hidden") ?? "true").toBe("true");
    view.rerender(list([back("a", { startedAt: new Date(TURN - 60_000).toISOString() }), agent("b")]));
    expect(rows().map((row) => row.dataset.key)).toEqual(["b"]);
  });

  it("keeps the room of agents that vanish from the roster", () => {
    const view = render(list([agent("a"), agent("b")]));
    const height = () => parseFloat(screen.getByTestId("subagent-rows").style.minHeight);
    const before = screen.getByTestId("subagent-rows").offsetHeight;
    view.rerender(list([]));
    expect(rows()).toHaveLength(0);
    expect(before).toBe(60);
    expect(height()).toBe(before);
  });
});
