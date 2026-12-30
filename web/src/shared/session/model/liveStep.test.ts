import { describe, expect, it } from "vitest";
import type { AgentEvent, SessionStateFacts } from "@/shared/api/agents";
import { backgroundRunningCalls, callText, liveStep, liveStepBesideAgents, type LiveStepState } from "./liveStep";
import type { TimelineItem, ToolInteraction } from "./types";

const stamp = (second: number) => new Date(Date.UTC(2026, 11, 22, 18, 0, second)).toISOString();
const ms = (second: number) => Date.parse(stamp(second));

const event = (second: number, over: Partial<AgentEvent>): AgentEvent => ({
  id: second,
  role: "assistant",
  content_text: null,
  tool_name: null,
  tool_input_json: null,
  tool_output_text: null,
  tool_call_id: null,
  timestamp: stamp(second),
  ...over,
});
const said = (second: number, role: string, text: string, over: Partial<AgentEvent> = {}): TimelineItem => ({
  kind: "message",
  event: event(second, { role, content_text: text, ...over }),
});
const thought = (second: number): TimelineItem => ({ kind: "reasoning", event: event(second, { role: "system", content_text: "Hm." }) });
const call = (second: number, command: string, doneAt: number | null, over: Partial<AgentEvent> = {}): Extract<TimelineItem, { kind: "tool" }> => {
  const callEvent = event(second, {
    tool_name: "Bash",
    tool_target: command,
    tool_call_id: command,
    tool_call_state: doneAt === null ? "running" : "completed",
    ...over,
  });
  const interaction: ToolInteraction = {
    key: command,
    toolName: "Bash",
    callEvent,
    resultEvent: doneAt === null ? null : event(doneAt, { role: "tool", tool_output_text: "ok" }),
    pairing: doneAt === null ? "pending" : "id",
    anchorId: second,
    timestamp: callEvent.timestamp,
    presentation: null,
  };
  return { kind: "tool", interaction };
};

const working: LiveStepState = { working: true, waiting: false, observedAtMs: ms(0), turnStartMs: ms(0) };
const waiting: LiveStepState = { ...working, working: false, waiting: true };
const registry = (observed: number, items: Array<Record<string, unknown>>) =>
  ({ state: items.length ? "pending" : "none", observed_at: stamp(observed), items, count: items.length, blocks_parent: true }) as unknown as SessionStateFacts["delegation"];

describe("agents that are back while the parent's report still lists them", () => {
  it("does not name them as what it waits on", () => {
    const delegation = registry(1, [
      { id: "agent-a", session_id: null, kind: "subagent", status: "running", description: "Audit web" },
      { id: "x", session_id: "session-b", kind: "subagent", status: "running", description: "Audit iOS" },
    ]);
    const label = (...back: string[]) => liveStep([], { ...waiting, delegation, agentsBack: new Set(back) })?.label;
    expect(label()).toBe("Audit web");
    expect(label("a")).toBe("Audit iOS");
    expect(label("a", "session-b")).toBe("Subagents are back");
  });
});

describe("liveStepBesideAgents", () => {
  const launch = (second: number, key: string) => call(second, key, null, { tool_name: "Agent" });
  const running = (...items: TimelineItem[]) => {
    for (const item of items) if (item.kind === "tool" && item.interaction.callEvent?.tool_name === "Agent") item.interaction.toolName = "Agent";
    return liveStep(items, working);
  };

  it("says what the list under it is when only agents run", () => {
    const step = running(launch(1, "a"), launch(2, "b"));
    expect(liveStepBesideAgents(step, 2)).toMatchObject({ kind: "background", calls: [], sinceMs: null, label: "Waiting on 2 subagents" });
    expect(liveStepBesideAgents(null, 1)?.label).toBe("1 subagent running");
  });

  it("keeps the parent's own step, and a launch the list does not have yet", () => {
    const mixed = liveStepBesideAgents(running(launch(1, "a"), call(3, "ls", null)), 1);
    expect(mixed).toMatchObject({ kind: "tool", sinceMs: ms(3) });
    expect(mixed?.calls.map((c) => c.key)).toEqual(["ls"]);
    const ahead = running(launch(1, "a"), launch(2, "b"));
    expect(liveStepBesideAgents(ahead, 1)).toBe(ahead);
    const thinking = running(said(1, "user", "Go"));
    expect(liveStepBesideAgents(thinking, 2)).toBe(thinking);
    expect(liveStepBesideAgents(null, 0)).toBeNull();
  });
});

describe("liveStep", () => {
  it("is thinking from the end of the last thing before the thoughts", () => {
    expect(liveStep([said(1, "user", "Go")], working)).toMatchObject({ kind: "thinking", sinceMs: ms(1) });
    expect(liveStep([said(1, "user", "Go"), call(2, "ls", 5), thought(7), thought(9)], working)).toMatchObject({ kind: "thinking", sinceMs: ms(5) });
  });

  it("is the calls that run, the longest first", () => {
    const step = liveStep([said(1, "user", "Go"), call(2, "a", null), call(3, "b", 4), call(4, "c", null)], working);
    expect(step?.kind).toBe("tool");
    expect(step?.calls.map((c) => c.key)).toEqual(["a", "c"]);
    expect(step?.sinceMs).toBe(ms(2));
  });

  it("moves past a call once the model speaks after it", () => {
    expect(liveStep([call(2, "a", null), thought(3)], working)?.kind).toBe("thinking");
  });

  it("is writing while a reply streams, and thinking once it is saved mid-turn", () => {
    const live = said(3, "assistant", "The cache", { event_origin: "live_provisional" });
    expect(liveStep([said(1, "user", "Go"), live], working)?.kind).toBe("writing");
    expect(liveStep([said(1, "user", "Go"), said(3, "assistant", "The cache filled it.")], working)?.kind).toBe("thinking");
  });

  it("is nothing at rest, but a newer row speaks before the state does", () => {
    const rest: LiveStepState = { ...working, working: false, observedAtMs: ms(2) };
    expect(liveStep([said(1, "user", "Go"), call(3, "a", null)], rest)?.kind).toBe("tool");
    expect(liveStep([said(1, "user", "Go"), call(2, "a", null)], rest)).toBeNull();
    const live = said(3, "assistant", "The cache", { event_origin: "live_provisional" });
    expect(liveStep([said(1, "user", "Go"), live], rest)?.kind).toBe("writing");
  });

  it("keeps thinking on the stream's word between a saved thought and a slow state read", () => {
    const rest: LiveStepState = { ...working, working: false, observedAtMs: ms(2) };
    expect(liveStep([said(1, "user", "Go"), thought(4)], rest)).toBeNull();
    expect(liveStep([said(1, "user", "Go"), thought(4)], { ...rest, streamAtMs: ms(3) })?.kind).toBe("thinking");
  });

  it("ends with the turn when the transcript knows first, and starts with the next", () => {
    const reply = said(5, "assistant", "Done.", { turn_end: { duration_ms: 4_000, ended_at: stamp(5) } });
    expect(liveStep([said(1, "user", "Go"), reply], working)).toBeNull();
    expect(liveStep([said(1, "user", "Go"), reply], { ...working, turnStartMs: ms(6) })).toMatchObject({ kind: "thinking", sinceMs: ms(6) });
  });

  it("leaves a question to its own card", () => {
    const question = call(2, "ask", null);
    question.interaction.toolName = "AskUserQuestion";
    expect(liveStep([question], working)).toBeNull();
  });

  it("names the command a waiting agent waits on, or the task when no call is loaded", () => {
    const moved = call(2, "make bench", 40, { background_task_id: "b1" });
    const delegation = registry(60, [{ id: "b1", kind: "shell", status: "running", description: "Bench", started_at: stamp(2) }]);
    expect(liveStep([moved], { ...waiting, delegation })).toMatchObject({ kind: "background", sinceMs: ms(2), calls: [{ key: "make bench" }] });
    expect(liveStep([], { ...waiting, delegation })).toMatchObject({ kind: "background", calls: [], label: "Bench", sinceMs: ms(2) });
  });
});

describe("backgroundRunningCalls", () => {
  const moved = call(2, "make bench", 40, { background_task_id: "b1" });
  it("trusts a newer registry over the call, and the call over an older one", () => {
    expect(backgroundRunningCalls([moved], registry(60, [])).size).toBe(0);
    expect(backgroundRunningCalls([moved], registry(10, [])).size).toBe(1);
    expect(backgroundRunningCalls([moved], registry(60, [{ id: "b1", status: "running" }])).size).toBe(1);
  });
});

describe("callText", () => {
  const presented = (over: Partial<AgentEvent>, label = "Shell", icon = "$") => {
    const { interaction } = call(1, "x", 2, over);
    return callText({ ...interaction, presentation: { icon, label, color: "warning", tier: "action", tool_name: "Bash" } as unknown as ToolInteraction["presentation"] });
  };
  it("separates the command from what it is for", () => {
    expect(presented({ tool_target: "cd a\n make b", tool_intent: "Build it", tool_intent_source: "authored" })).toEqual({ command: "cd a ↵ make b", name: null, text: "Build it" });
    expect(presented({ tool_target: "make b", tool_intent: "make b", tool_intent_source: "derived" })).toEqual({ command: "make b", name: null, text: null });
  });
  it("never calls prose or script code a command", () => {
    expect(presented({ tool_target: null, tool_intent: "Running a script", tool_intent_source: "derived" }, "Script")).toEqual({ command: null, name: null, text: "Running a script" });
    expect(presented({ tool_target: "const a = 1", tool_intent: "Running a script", tool_intent_source: "derived" }, "Script").command).toBeNull();
    expect(presented({ tool_target: "/a/b.ts", tool_intent: "b.ts", tool_intent_source: "derived" }, "Read", "R")).toEqual({ command: null, name: "Read", text: "b.ts" });
  });
});
