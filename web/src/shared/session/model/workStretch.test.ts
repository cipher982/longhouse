import { describe, expect, it } from "vitest";
import type { AgentEvent, AgentSessionProjectionItem } from "@/shared/api/agents";
import { buildTimelineModel } from "./timelineModel";
import { foldWork } from "./workStretch";
import { holdReply, unsavedReplies } from "./heldReplies";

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

describe("heldReplies", () => {
  const preview = (text: string, timestamp = "2026-12-02T10:00:05Z", over = {}) =>
    ({ event_id: id++, text, timestamp, role: "assistant", event_origin: "live_provisional", is_provisional: true, ...over }) as never;

  it("grows one reply in place and keeps its identity", () => {
    const first = holdReply([], preview("Hel"));
    const grown = holdReply(first, preview("Hello there"));
    expect(grown).toHaveLength(1);
    expect(grown[0]).toMatchObject({ text: "Hello there", event_id: first[0].event_id });
  });

  it("survives a commit that serves nothing, and a call after it", () => {
    const held = holdReply(holdReply([], preview("Done.")), preview("Read", undefined, { tool_name: "Read", kind: "tool" }));
    expect(unsavedReplies(held, [item("user", { content_text: "go", timestamp: "2026-12-02T10:00:01Z" })])).toHaveLength(1);
  });

  it("leaves when its saved row is drawn, or the conversation moved past it", () => {
    const held = holdReply([], preview("Done and tested"));
    expect(unsavedReplies(held, [say("Done and tested.\n\nMore.")])).toHaveLength(0);
    expect(unsavedReplies(held, [item("user", { content_text: "next", timestamp: "2026-12-02T10:01:00Z" })])).toHaveLength(0);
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
