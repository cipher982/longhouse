import { describe, expect, it } from "vitest";
import type { AgentEvent, AgentSessionProjectionItem } from "@/shared/api/agents";
import { buildTimelineModel } from "./timelineModel";
import { foldWork } from "./workStretch";
import { holdLive, unsavedLive, withLive } from "./liveItems";
import { isLivePreviewTimelineItem } from "./timelineModel";

let id = 1;
const item = (role: string, over: Partial<AgentEvent>): AgentSessionProjectionItem =>
  ({
    kind: "event",
    session_id: "s",
    timestamp: "2026-12-02T10:00:00Z",
    event: {
      id: id++, role, content_text: null, tool_name: null, tool_input_json: null, tool_output_text: null,
      tool_call_id: null, timestamp: "2026-12-02T10:00:00Z", in_active_context: true, is_head_branch: true, ...over,
    },
  }) as AgentSessionProjectionItem;
const call = (name: string, callId: string, state: "running" | "completed" = "completed") => [
  item("assistant", { tool_name: name, tool_call_id: callId, tool_input_json: {}, tool_call_state: state }),
  ...(state === "running" ? [] : [item("tool", { tool_name: name, tool_call_id: callId, tool_output_text: "ok" })]),
];
const thought = () => item("system", { interaction_kind: "provider_reasoning", content_text: "Looking at it." });
const say = (text: string, over: Partial<AgentEvent> = {}) => item("assistant", { content_text: text, ...over });
const fold = (items: AgentSessionProjectionItem[], options = {}) => foldWork(buildTimelineModel(items).items, options);
const shape = (items: AgentSessionProjectionItem[], options = {}) =>
  fold(items, options).map((entry) => (entry.kind === "work" ? `work:${entry.stretch.calls.length}` : entry.item.kind));

describe("foldWork", () => {
  it("is one row between messages, from the first call, running or not", () => {
    expect(shape([item("user", { content_text: "go" }), ...call("Read", "a"), thought(), ...call("Bash", "b"), ...call("Read", "c", "running"), say("done")]))
      .toEqual(["message", "work:3", "message"]);
    expect(shape([item("user", { content_text: "go" }), ...call("Read", "a", "running")])).toEqual(["message", "work:1"]);
  });

  it("keeps its key while it grows and while rows commit out of order", () => {
    const start = [item("user", { content_text: "go" })];
    const key = (items: AgentSessionProjectionItem[]) => fold(items).flatMap((e) => (e.kind === "work" ? [e.stretch.key] : []))[0];
    const [a, b] = [call("Read", "a"), call("Bash", "b")];
    expect(key([...start, ...b])).toBe(key([...start, ...a, ...b]));
  });

  it("leaves a question to the user on its own row", () => {
    expect(shape([...call("Read", "a"), ...call("AskUserQuestion", "q"), ...call("Read", "b")])).toEqual(["work:1", "tool", "work:1"]);
  });

  it("never folds assistant messages into work, whether commentary or final", () => {
    const items = [
      item("user", { content_text: "go" }),
      ...call("Read", "a"),
      say("Next file.", { message_phase: "commentary" }),
      ...call("Read", "b"),
      say("An approval text is about to hit your phone; reply YES.", { message_phase: "commentary" }),
      ...call("Bash", "c"),
      say("Done.", { message_phase: "final_answer" }),
    ];
    expect(shape(items)).toEqual(["message", "work:1", "message", "work:1", "message", "work:1", "message"]);
  });

  it("groups 3 or more consecutive standalone task_notification notices, leaves 1-2 separate, and never folds waiting notices", () => {
    const notice = (taskId: string, idx: number) =>
      item("system", {
        interaction_kind: "provider_notification",
        timestamp: `2026-12-02T10:00:0${idx}Z`,
        task_notification: {
          task_id: taskId,
          status: "completed",
          summary: `Background command "echo ${idx}" completed (exit code 0)`,
        },
      });
    const waiting = () =>
      item("system", {
        interaction_kind: "provider_notification",
        timestamp: "2026-12-02T10:00:00Z",
        waiting_background_agents: 3,
      });

    expect(shape([waiting(), notice("t1", 1), notice("t2", 2)])).toEqual([
      "provider_notification",
      "provider_notification",
      "provider_notification",
    ]);

    const folded = fold([waiting(), notice("t1", 1), notice("t2", 2), notice("t3", 3)]);
    expect(folded.map((e) => (e.kind === "work" ? `work:${e.stretch.items.length}` : e.item.kind))).toEqual([
      "provider_notification",
      "work:3",
    ]);
  });

  it("suppresses a redundant waiting_background_agents row right after a pending turn-end with the same count", () => {
    const items = [
      say("Normalizer split shipped.", {
        timestamp: "2026-12-02T10:00:00Z",
        turn_end: {
          duration_ms: 2_000,
          ended_at: "2026-12-02T10:00:00Z",
          pending_background_agents: 3,
        },
      }),
      item("system", {
        interaction_kind: "provider_notification",
        timestamp: "2026-12-02T10:00:01Z",
        waiting_background_agents: 3,
      }),
    ];
    expect(buildTimelineModel(items).items.map((entry) => entry.kind)).toEqual(["message"]);
  });
});

describe("live items", () => {
  const preview = (text: string, timestamp = "2026-12-02T10:00:05Z", over = {}) =>
    ({ event_id: id++, text, timestamp, role: "assistant", event_origin: "live_provisional", is_provisional: true, ...over }) as never;
  const liveCall = (callId: string, state: "running" | "completed", timestamp = "2026-12-02T10:00:06Z") =>
    preview(`cat ${callId}`, timestamp, {
      kind: "tool", tool_name: "bash", tool_call_id: callId, tool_call_state: state, tool_input_json: { command: `cat ${callId}` },
      tool_output_text: state === "completed" ? "ok" : null,
    });
  const liveThought = (text: string, timestamp = "2026-12-02T10:00:05Z") => preview(text, timestamp, { kind: "thinking", role: "system" });

  it("grows one reply in place and keeps its identity", () => {
    const first = holdLive([], preview("Hel"));
    const grown = holdLive(first, preview("Hello there"));
    expect(grown).toHaveLength(1);
    expect(grown[0]).toMatchObject({ text: "Hello there", event_id: first[0].event_id });
  });

  it("never shrinks a reply: an older frame that lands late is dropped", () => {
    const full = holdLive(holdLive([], preview("Done. Every file")), preview("Done. Every file is updated."));
    expect(holdLive(full, preview("Done. Every file"))).toBe(full);
  });

  it("survives a commit that serves nothing, and a call after it", () => {
    const held = holdLive(holdLive([], preview("Done.")), liveCall("a", "running"));
    expect(unsavedLive(held, [item("user", { content_text: "go", timestamp: "2026-12-02T10:00:01Z" })])).toHaveLength(2);
  });

  it("leaves when its saved row is drawn, or the agent answered a later message", () => {
    const held = holdLive([], preview("Done and tested"));
    expect(unsavedLive(held, [say("Done and tested.\n\nMore.")])).toHaveLength(0);
    const next = item("user", { content_text: "next", timestamp: "2026-12-02T10:01:00Z" });
    // A user row alone is a steer the reply may still be answering.
    expect(unsavedLive(held, [next])).toHaveLength(1);
    expect(unsavedLive(held, [next, item("system", { interaction_kind: "provider_reasoning", item: { kind: "reasoning" } as never, content_text: "On it.", timestamp: "2026-12-02T10:01:02Z" })])).toHaveLength(0);
  });

  it("draws calls only for LIVE_ROW_PROVIDERS, thoughts when enabled, and replies always", () => {
    const held = holdLive(holdLive(holdLive([], liveThought("Weighing it."), { rows: false, thoughts: true }), liveCall("a", "running")), preview("Done."));
    const kinds = (items: AgentSessionProjectionItem[]) => items.map((entry) => entry.event?.role);
    expect(kinds(withLive([], held, "s", { rows: false }))).toEqual(["assistant"]);
    expect(kinds(withLive([], held, "s", { rows: false, thoughts: true }))).toEqual(["system", "assistant"]);
    expect(kinds(withLive([], held, "s", { rows: true }))).toEqual(["system", "assistant", "assistant"]);
  });

  it("holds one row per call, updated in place by its id", () => {
    const started = holdLive(holdLive([], liveCall("a", "running")), liveCall("b", "running"));
    const done = holdLive(started, liveCall("a", "completed", "2026-12-02T10:00:09Z"));
    expect(done).toHaveLength(2);
    expect(done[0]).toMatchObject({ tool_call_id: "a", tool_call_state: "completed", timestamp: "2026-12-02T10:00:06Z", event_id: started[0].event_id });
    expect(holdLive(done, liveCall("a", "completed", "2026-12-02T10:00:09Z"))).toBe(done);
  });

  it("keeps a call's arguments when its end frame carries none", () => {
    const started = holdLive([], { ...liveCall("a", "running"), tool_intent: "cat a", tool_intent_source: "derived" } as never);
    const ended = holdLive(started, { ...liveCall("a", "completed"), tool_input_json: null, text: '{"argv": []}' } as never);
    expect(ended[0]).toMatchObject({ tool_call_state: "completed", tool_input_json: { command: "cat a" }, tool_intent: "cat a" });
  });

  it("grows a thought in place and starts a new one for the next block", () => {
    const first = holdLive([], liveThought("Reviewing the config"));
    const grown = holdLive(first, liveThought("Reviewing the config files first.", "2026-12-02T10:00:07Z"));
    expect(grown).toHaveLength(1);
    expect(grown[0]).toMatchObject({ text: "Reviewing the config files first.", event_id: first[0].event_id });
    expect(holdLive(grown, liveThought("Checking the tests next."))).toHaveLength(2);
  });

  it("starts a new thought for a block that opens like the last one, or comes after a call", () => {
    const first = holdLive([], liveThought("Let's inspect the config file."));
    // The next block streams its first word: shorter, so not the same thought.
    expect(holdLive(first, liveThought("Let's"))).toHaveLength(2);
    const afterCall = holdLive(holdLive(first, liveCall("a", "running")), liveThought("Let's inspect the config file. Then the tests."));
    expect(afterCall).toHaveLength(3);
    expect(afterCall[0].text).toBe("Let's inspect the config file.");
  });

  it("draws the work before anything is saved, in one work row", () => {
    const user = item("user", { content_text: "go", timestamp: "2026-12-02T10:00:01Z" });
    let held = holdLive([], liveThought("Reading the config first."));
    held = holdLive(held, liveCall("a", "completed"));
    held = holdLive(held, liveCall("b", "running"));
    const items = withLive([user], unsavedLive(held, [user]), "s", { rows: true });
    expect(shape(items)).toEqual(["message", "work:2"]);
    const model = buildTimelineModel(items);
    expect(model.items.filter(isLivePreviewTimelineItem)).toHaveLength(3);
    const done = model.items.find((entry) => entry.kind === "tool" && entry.interaction.callEvent?.tool_call_id === "a");
    expect(done?.kind === "tool" && done.interaction.resultEvent?.tool_output_text).toBe("ok");
  });

  it("gives way to the saved call with the same id, and to a turn saved at its end", () => {
    let held = holdLive([], liveThought("Reading the config first."));
    held = holdLive(held, liveCall("a", "completed"));
    held = holdLive(held, liveCall("b", "running"));
    // OMP saves a call start while the rest of the turn is unsaved: it says less than the live call, which stays.
    const start = item("assistant", { tool_name: "bash", tool_call_id: "a", tool_call_state: "running", item: { kind: "tool_start" } as never, timestamp: "2026-12-02T10:00:06Z" });
    expect(unsavedLive(held, [start])).toHaveLength(3);
    // A parallel call finishing is not the agent moving on: a running call stays.
    expect(unsavedLive(held, [...call("bash", "c").map((entry) => ({ ...entry, event: { ...entry.event!, timestamp: "2026-12-02T10:00:20Z" } }))])).toHaveLength(3);
    // A steer is not the agent's work: nothing gives way to it.
    expect(unsavedLive(held, [item("user", { content_text: "also", timestamp: "2026-12-02T10:00:30Z" })])).toHaveLength(3);
    // The whole turn, saved when it ends.
    const saved = [
      item("system", { interaction_kind: "provider_reasoning", item: { kind: "reasoning" } as never, content_text: "Reading the config first.", timestamp: "2026-12-02T10:01:00Z" }),
      ...call("bash", "a").map((entry) => ({ ...entry, event: { ...entry.event!, timestamp: "2026-12-02T10:01:00Z" } })),
      item("assistant", { tool_name: "bash", tool_call_id: "b", tool_input_json: {}, tool_call_state: "completed", timestamp: "2026-12-02T10:01:00Z" }),
    ];
    expect(unsavedLive(held, saved)).toHaveLength(0);
  });

  it("holds a replayed thought frame once, even after a call", () => {
    const thought = liveThought("Reading the config first, then the tests that cover it.");
    const held = holdLive(holdLive(holdLive([], thought), liveCall("a", "running")), thought);
    expect(held).toHaveLength(2);
  });

  it("never runs a finished call again, and keeps its output", () => {
    const done = holdLive([], liveCall("a", "completed"));
    expect(holdLive(done, liveCall("a", "running"))).toBe(done);
    const grown = holdLive(done, { ...liveCall("a", "completed"), tool_output_text: null, text: "later" } as never);
    expect(grown[0]).toMatchObject({ tool_call_state: "completed", tool_output_text: "ok" });
  });

  it("keeps a short thought when the next block contains its words", () => {
    const first = holdLive([], liveThought("Checking tests."));
    expect(holdLive(first, liveThought("Now that I'm done Checking tests. I'll edit config."))).toHaveLength(2);
  });

  it("settles a call still running here when the run ended", () => {
    const held = holdLive([], liveCall("a", "running"));
    const [callRow] = withLive([], held, "s", { rows: true, runEnded: true });
    expect(callRow.event?.tool_call_state).toBe("completed");
  });

  it("draws one row for a call OMP saved a start for and the stream finished", () => {
    const start = item("assistant", { tool_name: "bash", tool_call_id: "a", tool_call_state: "running", item: { kind: "tool_start" } as never, timestamp: "2026-12-02T10:00:06Z" });
    const items = withLive([start], unsavedLive(holdLive([], liveCall("a", "completed")), [start]), "s", { rows: true });
    const calls = buildTimelineModel(items).items.filter((entry) => entry.kind === "tool");
    expect(calls).toHaveLength(1);
    expect(calls[0].kind === "tool" && calls[0].interaction.callEvent?.tool_call_state).toBe("completed");
  });

  it("draws live work where its saved rows will sort around a steer that landed while it ran", () => {
    const user = item("user", { content_text: "go", timestamp: "2026-12-02T10:00:01Z" });
    const steer = item("user", { content_text: "also check the tests", timestamp: "2026-12-02T10:00:20Z" });
    const held = holdLive(holdLive([], liveThought("Reading the config first.")), liveCall("late", "running", "2026-12-02T10:00:25Z"));
    const order = (provider: string) =>
      withLive([user, steer], held, "s", { rows: true, provider }).map((entry) => entry.event?.content_text ?? entry.event?.tool_call_id);
    // OMP and Pi stamp an entry when they append it: the steer, saved first, sorts above the work.
    expect(order("omp")).toEqual(["go", "also check the tests", "Reading the config first.", "late"]);
    // A provider that stamps an item when it started keeps it at that time.
    expect(order("antigravity")).toEqual(["go", "Reading the config first.", "also check the tests", "late"]);
  });

  it("gives a thought way to its saved row by its words, whatever the saved row's time", () => {
    const held = holdLive([], liveThought("Reading the config first.", "2026-12-02T10:00:30Z"));
    const saved = item("system", { interaction_kind: "provider_reasoning", item: { kind: "reasoning" } as never, content_text: "Reading the config first. It names the repos.", timestamp: "2026-12-02T10:00:10Z" });
    expect(unsavedLive(held, [saved])).toHaveLength(0);
  });

  it("does not give a thought way to the same words saved in an earlier turn", () => {
    const held = holdLive([], liveThought("Reading the config first.", "2026-12-02T10:00:30Z"));
    const earlier = item("system", { interaction_kind: "provider_reasoning", item: { kind: "reasoning" } as never, content_text: "Earlier: Reading the config first. It was fine.", timestamp: "2026-12-01T10:00:10Z" });
    const ask = item("user", { content_text: "again", timestamp: "2026-12-02T10:00:20Z" });
    expect(unsavedLive(held, [earlier, ask])).toHaveLength(1);
  });
});

describe("provisional tool starts", () => {
  const start = (name: string, callId: string) =>
    item("assistant", { tool_name: name, tool_call_id: callId, tool_input_json: {}, tool_call_state: "running", item: { kind: "tool_start" } });

  it("shows announced tools while the turn runs", () => {
    expect(shape([item("user", { content_text: "go" }), start("read", "0_tool_a"), start("bash", "1_tool_a")])).toEqual(["message", "work:2"]);
  });

  it("gives way to the complete call once it lands, even if the start was cached earlier", () => {
    const items = [item("user", { content_text: "go" }), start("read", "0_tool_a"), start("bash", "1_tool_a"), thought(), ...call("read", "0_tool_a"), ...call("bash", "1_tool_a"), say("done")];
    expect(shape(items)).toEqual(["message", "work:2", "message"]);
    const calls = fold(items).flatMap((entry) => (entry.kind === "work" ? entry.stretch.calls : []));
    expect(calls.every((interaction) => interaction.callEvent?.item?.kind !== "tool_start")).toBe(true);
  });
});
