import { describe, expect, it } from "vitest";
import type { AgentEvent, AgentSessionProjectionItem } from "@/shared/api/agents";
import { buildTimelineModel } from "./timelineModel";
import { holdLive, unsavedLive, withLive } from "./liveItems";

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
  withLive(saved, unsavedLive(held, saved), "s", { rows: false, provider });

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
    expect(texts(withLive([prompt, steer], streaming, "s", { rows: false, provider: "claude" }))).toEqual([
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
