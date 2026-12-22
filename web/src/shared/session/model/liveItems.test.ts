import { describe, expect, it } from "vitest";
import type { AgentEvent, AgentSessionProjectionItem } from "@/shared/api/agents";
import { anchoredIndex, splitInputRows } from "./inputRows";
import { buildTimelineModel, isLivePreviewTimelineItem } from "./timelineModel";
import { holdLive, unsavedLive, withLive, withLiveOutput } from "./liveItems";

let id = 1;
const at = (second: number) => `2026-12-11T10:00:${String(second).padStart(2, "0")}Z`;
const row = (role: string, second: number, over: Partial<AgentEvent> = {}): AgentSessionProjectionItem =>
  ({
    kind: "event",
    session_id: "s",
    timestamp: at(second),
    event: {
      id: id++, role, content_text: null, tool_name: null, tool_input_json: null, tool_output_text: null,
      tool_call_id: null, timestamp: at(second), in_active_context: true, is_head_branch: true, ...over,
    },
  }) as AgentSessionProjectionItem;
const user = (text: string, second: number) => row("user", second, { content_text: text });
const reply = (text: string, second: number) => row("assistant", second, { content_text: text });
/** A stream frame: `seq` is the provider's sequence within its message, as Claude, Pi and OMP Helm send it. */
const frame = (text: string, second: number, seq = 1) =>
  ({ event_id: seq, text, timestamp: at(second), role: "assistant", event_origin: "live_provisional", is_provisional: true, kind: "reply" }) as never;
const texts = (items: AgentSessionProjectionItem[]) => items.map((item) => item.event?.content_text);
const drawn = (saved: AgentSessionProjectionItem[], held: ReturnType<typeof holdLive>, provider?: string) =>
  withLive(saved, unsavedLive(held, saved, provider), "s", { provider });

describe("a live reply becomes its saved row in place", () => {
  const prompt = user("Check the config.", 0);
  const streaming = holdLive(holdLive([], frame("The config", 5)), frame("The config names three repos.", 6, 2));

  it("stays when the owner's steer is saved while it streams", () => {
    // 2026-12-11 audit A6: any saved row newer than the reply took it away, a steer included,
    // so the reply vanished until its own saved row landed.
    const steer = user("Also check the tests.", 8);
    expect(unsavedLive(streaming, [prompt, steer])).toHaveLength(1);
  });

  it("is drawn where its saved row will sort: below a steer saved before it", () => {
    // Claude, Codex, Pi and OMP stamp a row when they write it, after the reply's last word.
    // A steer the page has while the reply is still live was written first, so the saved reply sorts below it.
    const steer = user("Also check the tests.", 8);
    expect(texts(withLive([prompt, steer], streaming, "s", { provider: "claude" }))).toEqual([
      "Check the config.",
      "Also check the tests.",
      "The config names three repos.",
    ]);
    const saved = [prompt, steer, reply("The config names three repos.", 12)];
    expect(texts(drawn(saved, streaming, "claude"))).toEqual(texts(drawn([prompt, steer], streaming, "claude")));
  });

  it("is drawn at its start for a provider that stamps a saved reply when it starts", () => {
    // OpenCode stamps a part, Antigravity a step, with the time it started.
    const steer = user("Also check the tests.", 8);
    const live = texts(drawn([prompt, steer], streaming, "antigravity"));
    expect(live).toEqual(["Check the config.", "The config names three repos.", "Also check the tests."]);
    expect(texts(drawn([prompt, reply("The config names three repos.", 4), steer], streaming, "antigravity"))).toEqual(live);
  });

  it("gives way to its saved row when the saved text breaks lines the stream did not", () => {
    // Codex joins a message's parts with a newline the live text does not have; Antigravity stamps the row
    // when the step started, before the first frame, so its time does not retire the preview either.
    const held = holdLive([], frame("Two fixes.Both are pushed.", 5));
    expect(unsavedLive(held, [prompt, reply("Two fixes.\nBoth are pushed.", 4)])).toHaveLength(0);
  });

  it("gives way once the agent answered a later message, if its own row never came", () => {
    // An interrupted reply is never saved: the conversation moving on retires it.
    const next = user("Never mind, do this instead.", 9);
    expect(unsavedLive(streaming, [prompt, next])).toHaveLength(1);
    expect(unsavedLive(streaming, [prompt, next, row("assistant", 11, { tool_name: "Read", tool_call_id: "c1", tool_input_json: {} })])).toHaveLength(0);
  });

  it("draws two live replies as two rows when the stream numbers each message from 1", () => {
    // Claude, Pi and OMP Helm restart `seq` with every message, so both previews arrive as event 1.
    const two = holdLive(holdLive([], frame("Reading the config.", 5)), frame("Now the tests.", 9));
    const model = buildTimelineModel(drawn([prompt], two, "claude"));
    const ids = model.items.flatMap((item) => (item.kind === "message" ? [item.event.id] : []));
    expect(ids).toHaveLength(3);
    expect(new Set(ids).size).toBe(3);
  });

  it("places a reply that arrived already complete above a later saved user message", () => {
    // Codex async messages (`request_user_input_async`, `send_message_to_user_async`)
    // emit item/completed with no prior streaming deltas, so their first timestamp is
    // already final. Even before the durable row lands, a later reply must stay below it.
    const asyncQuestion = holdLive([], {
      event_id: 1,
      text: "Use the broader key?",
      timestamp: at(5),
      role: "assistant",
      event_origin: "live_provisional",
      is_provisional: true,
      is_complete: true,
      kind: "reply",
    } as never);
    const answer = user("solve it on your own", 23);
    expect(texts(drawn([prompt, answer], asyncQuestion, "codex"))).toEqual([
      "Check the config.",
      "Use the broader key?",
      "solve it on your own",
    ]);
  });

  it("keeps a streamed reply below a mid-reply steer and above a reply sent after it completes", () => {
    const partial = holdLive([], {
      event_id: 1,
      text: "Working on",
      timestamp: at(5),
      role: "assistant",
      event_origin: "live_provisional",
      is_provisional: true,
      is_complete: false,
      kind: "reply",
    } as never);
    // Final frame repeats the exact same text while flipping is_complete=true (Codex item/completed).
    const grown = holdLive(partial, {
      event_id: 2,
      text: "Working on it now.",
      timestamp: at(10),
      role: "assistant",
      event_origin: "live_provisional",
      is_provisional: true,
      is_complete: false,
      kind: "reply",
    } as never);
    const completed = holdLive(grown, {
      event_id: 3,
      text: "Working on it now.",
      timestamp: at(12),
      role: "assistant",
      event_origin: "live_provisional",
      is_provisional: true,
      is_complete: true,
      kind: "reply",
    } as never);
    expect(completed[0]?.is_complete).toBe(true);
    const steer = user("Also check docs.", 8);
    expect(texts(drawn([prompt, steer], completed, "codex"))).toEqual([
      "Check the config.",
      "Also check docs.",
      "Working on it now.",
    ]);
    const followUp = user("Now ship it.", 15);
    expect(texts(drawn([prompt, steer, followUp], completed, "codex"))).toEqual([
      "Check the config.",
      "Also check docs.",
      "Working on it now.",
      "Now ship it.",
    ]);
    // OMP over Cursor flushes the whole turn at turn end, so OMP stays at the tail.
    expect(texts(drawn([prompt, steer, followUp], completed, "omp"))).toEqual([
      "Check the config.",
      "Also check docs.",
      "Now ship it.",
      "Working on it now.",
    ]);
  });

  it("ignores a stale incomplete frame after a reply has already completed", () => {
    const completed = holdLive([], {
      event_id: 1,
      text: "All done.",
      timestamp: at(5),
      role: "assistant",
      event_origin: "live_provisional",
      is_provisional: true,
      is_complete: true,
      kind: "reply",
    } as never);
    const stale = holdLive(completed, {
      event_id: 1,
      text: "All done.",
      timestamp: at(5),
      role: "assistant",
      event_origin: "live_provisional",
      is_provisional: true,
      is_complete: false,
      kind: "reply",
    } as never);
    expect(stale).toBe(completed);
    expect(stale[0]?.is_complete).toBe(true);
  });
});

describe("a live call from a provider that saves within seconds", () => {
  const prompt = user("Check the build.", 0);
  const call = (toolCallId: string, target: string, second: number, state = "running", over: object = {}) =>
    ({
      event_id: second, text: target, timestamp: at(second), role: "assistant", event_origin: "live_provisional", is_provisional: true,
      kind: "tool", tool_name: "exec_command", tool_call_id: toolCallId, tool_call_state: state, tool_target: target, ...over,
    }) as never;
  const savedCall = (toolCallId: string, target: string, second: number, state = "running") =>
    row("assistant", second, { tool_name: "exec", tool_call_id: toolCallId, tool_call_state: state as never, tool_target: target });
  const left = (saved: AgentSessionProjectionItem[], provider = "codex") => unsavedLive(holdLive([], call("live", "make check", 5)), saved, provider);

  it("shows until its saved row does, under whatever id that has", () => {
    expect(left([prompt])).toHaveLength(1);
    // The script around it is saved and still runs.
    expect(left([prompt, savedCall("script", "text(run())", 4)])).toHaveLength(0);
    // The same command, saved and already done.
    expect(left([prompt, savedCall("other", "make check", 4, "completed")])).toHaveLength(0);
    // Anything the agent did after it.
    expect(left([prompt, savedCall("later", "ls", 9, "completed")])).toHaveLength(0);
  });

  it("is not hidden by an earlier call, or by the last turn's", () => {
    expect(left([prompt, savedCall("before", "ls", 4, "completed")])).toHaveLength(1);
    expect(left([savedCall("old", "make check", 0), user("again", 2)])).toHaveLength(1);
  });

  it("waits for its own id when the provider keeps one", () => {
    expect(left([prompt, savedCall("other", "make check", 6)], "omp")).toHaveLength(1);
    expect(left([prompt, savedCall("live", "make check", 6)], "omp")).toHaveLength(0);
  });

  it("keeps its place when what the agent did next is saved first", () => {
    const held = holdLive(holdLive([], frame("Checking the build.", 4)), call("live", "make check", 5));
    const saved = [prompt, reply("It is green.", 8)];
    const drawn = withLive(saved, unsavedLive(held, saved, "claude"), "s", { provider: "claude" });
    expect(drawn.map((item) => item.event?.tool_call_id ?? item.event?.content_text)).toEqual(["Check the build.", "live", "It is green."]);
    // The call is saved before the reply that led to it.
    const callFirst = [prompt, savedCall("live", "make check", 5)];
    const early = withLive(callFirst, unsavedLive(held, callFirst, "claude"), "s", { provider: "claude" });
    expect(early.map((item) => item.event?.tool_call_id ?? item.event?.content_text)).toEqual(["Check the build.", "Checking the build.", "live"]);
  });

  it("fills in its saved start, so what the server placed after that row stays there", () => {
    // Session 830d8dd0, 2026-12-22: five calls were live and saved as starts, and an input the
    // server put after the fifth was drawn above the first, since the live copies replaced the rows.
    const starts = [1, 2, 3].map((second) =>
      row("assistant", second, { tool_name: "bash", tool_call_id: `c${second}`, tool_call_state: "running" as never, item: { kind: "tool_start" } as never }));
    const input = { kind: "input", session_id: "s", timestamp: at(9), placement: "anchored", input: { client_request_id: "r", text: "placed", intent: "auto", status: "delivered" } } as never;
    const split = splitInputRows([user("Run them.", 0), ...starts, input]);
    let held: ReturnType<typeof holdLive> = [];
    for (const second of [1, 2]) held = holdLive(held, call(`c${second}`, `step ${second}`, second, "completed", { tool_output_text: "ok" }));
    held = holdLive(held, call("c3", "step 3", 3));
    const rows = withLive(split.items, unsavedLive(held, split.items, "omp"), "s", { provider: "omp" });
    const model = buildTimelineModel(rows).items;
    expect(model.some(isLivePreviewTimelineItem)).toBe(false);
    expect(anchoredIndex(split.inputRows[0].after, model, model.length, split.order)).toBe(model.length);
    // The rows still say what the stream knows.
    expect(rows.filter(({ event }) => event?.role === "assistant").map(({ event }) => event!.tool_call_state)).toEqual(["completed", "completed", "running"]);
    expect(rows.filter(({ event }) => event?.role === "tool")).toHaveLength(2);
  });

  it("leaves once its full row is saved, though the page still holds its start", () => {
    const start = row("assistant", 5, { tool_name: "bash", tool_call_id: "live", tool_call_state: "running" as never, item: { kind: "tool_start" } as never });
    const held = holdLive([], call("live", "make check", 5, "completed", { tool_output_text: "ok" }));
    expect(unsavedLive(held, [start], "omp")).toHaveLength(1);
    expect(unsavedLive(held, [start, savedCall("live", "make check", 5, "completed")], "omp")).toHaveLength(0);
  });

  it("stays finished when only its start is saved", () => {
    const held = holdLive([], call("live", "make check", 5, "completed"));
    expect(unsavedLive(held, [prompt, savedCall("live", "make check", 5)], "claude")).toHaveLength(1);
    expect(unsavedLive(held, [prompt, savedCall("live", "make check", 5, "completed")], "claude")).toHaveLength(0);
  });

  it("stops running when the agent did", () => {
    const held = holdLive([], call("live", "make check", 5));
    const state = (stoppedAt: number) => withLive([prompt], held, "s", { stoppedAt })[1].event?.tool_call_state;
    expect(state(Date.parse(at(4)))).toBe("running");
    expect(state(Date.parse(at(9)))).toBe("completed");
  });

  it("lends its output to the saved row that runs it", () => {
    const output = (saved: AgentSessionProjectionItem[], preview: never) =>
      withLiveOutput(saved, preview).map((item) => item.event?.tool_output_text ?? null);
    const printing = call("live", "make check", 5, "running", { tool_output_text: "ok 1" });
    const [first, second] = [savedCall("a", "ls", 3), savedCall("b", "make check", 4)];
    expect(output([prompt, first, second], printing)).toEqual([null, null, "ok 1"]);
    expect(output([prompt, first], printing)).toEqual([null, "ok 1"]);
    // Two run and neither is it: no guess.
    expect(output([prompt, first, savedCall("c", "pwd", 4)], printing)).toEqual([null, null, null]);
    const rows = [prompt, first];
    expect(withLiveOutput(rows, call("a", "ls", 5, "completed", { tool_output_text: "x" }))).toBe(rows);
  });

  it("names the command running in a script that names none", () => {
    const script = row("assistant", 4, {
      tool_name: "exec", tool_call_id: "script", tool_call_state: "running" as never, tool_input_json: "text(await run())",
      tool_intent: "Running a script", tool_presentation: { rule_id: "codex:exec:script", label: "Script" } as never,
    });
    const live = call("live", "cd /repo && make check", 5, "running", { tool_name: "shell", tool_intent: "make check", tool_intent_source: "derived" });
    expect(withLiveOutput([prompt, script], live)[1].event).toMatchObject({
      tool_name: "shell", tool_intent: "make check", tool_target: "cd /repo && make check", tool_presentation: null, tool_input_json: "text(await run())",
    });
    // A command an earlier script left running is not this one's.
    const rows = [prompt, script];
    expect(withLiveOutput(rows, call("live", "make check", 3))).toBe(rows);
    // A row the server named keeps its own words.
    const named = [prompt, savedCall("a", "ls", 4)];
    expect(withLiveOutput(named, live)).toBe(named);
  });
});
