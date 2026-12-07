/** Generated tapes: one per UI state the transcript and dock must hold through. */
import { readFileSync } from "node:fs";
import path from "node:path";
import { makeEvent, projectionEvent } from "../../ui-fixtures/sessionDetailStress";
import type { Item, Preview, Tape } from "./tape";
import { TAPE_EPOCH, toolPreview } from "./tape";

export const SESSION_ID = "session-detail-stress";
// The page runs on the real clock, so the player moves T0 to when the tape starts.
const T0 = TAPE_EPOCH;
let nextId = 700_000;
const ts = (ms: number) => new Date(T0 + ms).toISOString();

const row = (role: string, at: number, over: Record<string, unknown>): Item =>
  projectionEvent(makeEvent(nextId++, role, ts(at), over as never), SESSION_ID);

interface CallSpec { tool: string; input: Record<string, unknown>; output: string; failed?: boolean; intent?: string }

class Builder {
  at = 300;
  get clock() {
    return this.at;
  }
  steps: Tape["steps"] = [];
  push(step: Tape["steps"][number]["step"], advance = 60) {
    this.steps.push({ at: this.at, step });
    this.at += advance;
    return this;
  }
  think(text: string) {
    this.push({ kind: "activity", state: "thinking" }, 10);
    this.push({ kind: "preview", preview: { kind: "thinking", text, timestamp: ts(this.clock) } as Preview }, 200);
    return this.push({ kind: "ingest", items: [row("system", this.clock, { interaction_kind: "provider_reasoning", item: { kind: "reasoning", visibility: "full" }, content_text: text })] });
  }
  call({ tool, input, output, failed, intent }: CallSpec, holdMs = 160) {
    const callId = `replay-${nextId}`;
    const call = row("assistant", this.clock, { tool_name: tool, tool_input_json: input, tool_call_id: callId, tool_call_state: "running", ...(intent ? { tool_intent: intent, tool_intent_source: "authored" } : {}) });
    const headline = call.event!.tool_intent ?? tool;
    this.push({ kind: "activity", state: "executing", headline }, 10);
    this.push({ kind: "preview", preview: toolPreview(call.event!, "running") }, 40);
    this.push({ kind: "ingest", items: [call] }, holdMs);
    const state = failed ? "failed" : "completed";
    this.push({ kind: "preview", preview: toolPreview(call.event!, "completed", output) }, 30);
    return this.push({
      kind: "ingest",
      items: [
        { ...call, event: { ...call.event!, tool_call_state: state } } as Item,
        row("tool", this.clock, { tool_name: tool, tool_call_id: callId, tool_output_text: output, tool_call_state: state }),
      ],
    });
  }
  say(text: string, over: Record<string, unknown> = {}) {
    for (const part of [0.4, 1]) {
      this.push({ kind: "preview", preview: { kind: "reply", text: text.slice(0, Math.ceil(text.length * part)), timestamp: ts(this.clock) } }, 70);
    }
    return this.push({ kind: "ingest", items: [row("assistant", this.clock, { content_text: text, ...over })] });
  }
  end() {
    this.at += 200;
    return this.push({ kind: "activity", state: "quiescent" });
  }
}

const read = (i: number): CallSpec => ({ tool: "Read", input: { file_path: `/repo/src/file_${i}.ts` }, output: `contents ${i}` });
const bash = (i: number, over: Partial<CallSpec> = {}): CallSpec => ({
  tool: "Bash",
  input: { command: `uv run pytest -q tests/test_${i}.py`, description: `Run test file ${i}` },
  output: `${i} passed`,
  intent: `Run test file ${i}`,
  ...over,
});
const edit = (i: number): CallSpec => ({ tool: "Edit", input: { file_path: `/repo/src/edit_${i}.ts`, old_string: "a\n", new_string: `a\nb${i}\n` }, output: "Updated" });
const REPO = path.resolve(import.meta.dirname, "../../..");

/** One tool per canonical label, read from the product: a new label is played the day it lands. */
export function toolPerLabel(): string[] {
  const tiers = JSON.parse(readFileSync(path.join(REPO, "config/tool-tiers.json"), "utf8")) as { labels: Record<string, string>; tools: Record<string, { label: string }> };
  return Object.keys(tiers.labels).map((label) => {
    const tool = Object.keys(tiers.tools).find((name) => tiers.tools[name].label === label);
    if (!tool && label !== "Tool") throw new Error(`no tool in config/tool-tiers.json carries the label ${label}`);
    return tool ?? "SomeUnknownTool";
  });
}

/** Every state the server can present, read from its contract. */
export function presentationKeys(): string[] {
  const contract = readFileSync(path.join(REPO, "server/zerg/services/session_state_contract.py"), "utf8");
  const block = /^PRIMARY_PRESENTATION_KEYS[^(]*\(([^)]*)\)/m.exec(contract)?.[1];
  const keys = [...(block ?? "").matchAll(/"([a-z_]+)"/g)].map((m) => m[1]);
  if (keys.length === 0) throw new Error("PRIMARY_PRESENTATION_KEYS not found in session_state_contract.py");
  return keys;
}

const FINAL = "Done. Every file in the list is updated and the tests pass.\n\nTwo follow-ups are worth a look when you have time.";

function tape(name: string, about: string, build: (b: Builder) => void, over: Partial<Tape> = {}): Tape {
  const b = new Builder();
  build(b);
  return { name, about, provider: "claude", before: [], steps: b.steps, ...over };
}

export function stateTapes(): Tape[] {
  return [
    tape("thinking_then_tools", "Thoughts alternate with single calls, the shape that fills a page.", (b) => {
      for (let i = 0; i < 6; i++) b.think(`Looking at part ${i}. The parser reads this before the header, so I check it first.`).call(i % 2 ? bash(i) : read(i));
      b.say(FINAL).end();
    }),
    tape("burst_100_calls", "A hundred quick calls with no prose.", (b) => {
      for (let i = 0; i < 100; i++) b.call(i % 5 === 0 ? bash(i) : read(i), 10);
      b.say(FINAL).end();
    }),
    tape("edits", "Edits mixed with reads: the work row names the files.", (b) => {
      for (let i = 0; i < 5; i++) b.call(read(i)).call(edit(i));
      b.say(FINAL).end();
    }),
    tape("failure_mid_turn", "A call fails and the agent moves on.", (b) => {
      b.think("Running the suite first.").call(bash(1)).call(bash(2, { failed: true, output: "Process exited with code 1\nOutput:\nAssertionError: 3 != 4" })).think("One assertion is stale; fixing it.").call(edit(1)).call(bash(2)).say(FINAL).end();
    }),
    tape("failure_ends_turn", "The last call fails and the turn stops there.", (b) => {
      b.think("Deploying.").call(bash(1)).call(bash(9, { failed: true, output: "Process exited with code 2\nOutput:\nerror: no space left on device" })).end();
    }),
    tape("failure_storm", "Twenty failing retries in a row.", (b) => {
      for (let i = 0; i < 20; i++) b.call(bash(7, { failed: true, output: `Process exited with code 1\nOutput:\nretry ${i} refused` }), 20);
      b.say("The endpoint refuses every retry. It needs a new token.").end();
    }),
    tape("commentary_between_calls", "Text the provider marked commentary sits between calls.", (b) => {
      for (let i = 0; i < 4; i++) b.say(`Checking file ${i} next, since the other phases read its output.`, { message_phase: "commentary" }).call(read(i)).call(bash(i));
      b.say(FINAL, { message_phase: "final_answer" }).end();
    }),
    tape("long_silent_call", "One call runs for a long time with no output.", (b) => {
      b.think("This build takes a while.").push({ kind: "activity", state: "executing", headline: "Build the release image" }, 10);
      b.call({ tool: "Bash", input: { command: "make image", description: "Build the release image" }, output: "built", intent: "Build the release image" }, 4_000).say(FINAL).end();
    }),
    tape("subagents", "Three workers start, run and finish; the agent waits on them.", (b) => {
      b.call(read(1)).push({ kind: "activity", state: "executing", headline: "Waiting on 3 agents", agents: ["Audit web", "Audit iOS", "Audit server"] }, 500);
      b.push({ kind: "activity", state: "executing", headline: "Waiting on 1 agent", agents: ["Audit server"] }, 400);
      b.push({ kind: "activity", state: "thinking", agents: [] }, 200).say(FINAL).end();
    }),
    tape("plan_progress", "The plan appears mid-turn and advances.", (b) => {
      for (let i = 0; i < 5; i++) b.push({ kind: "activity", state: "executing", headline: `Step ${i}`, planDone: i, planTotal: 5 }, 120).call(read(i));
      b.say(FINAL).end();
    }),
    tape("question", "The agent asks and waits.", (b) => {
      b.call(read(1)).push({ kind: "activity", state: "executing", headline: "Asking a question", waiting: "question" }, 600);
      b.push({ kind: "activity", state: "thinking" }, 200).say(FINAL).end();
    }, { dockMayGrow: true }),
    tape("every_tool", "One call per tool label the product knows.", (b) => {
      for (const tool of toolPerLabel().filter((name) => !/ask|question|permission|approval/i.test(name))) {
        b.call({ tool, input: { description: `Use ${tool}` }, output: "ok", intent: `Use ${tool}` });
      }
      b.say(FINAL).end();
    }),
    tape("every_state", "Every state the server can present, one after another.", (b) => {
      for (const key of presentationKeys()) b.push({ kind: "activity", state: "quiescent", present: key }, 900);
      b.end();
    }),
    tape("send_then_work", "The owner sends, then the agent thinks and works.", (b) => {
      b.push({ kind: "send", text: "REPLAY_SEND please clean up everything you found" }, 900);
      b.push({ kind: "ingest", items: [row("user", b.clock, { content_text: "REPLAY_SEND please clean up everything you found", input_origin: { authored_via: "longhouse", origin: "user", client_request_id: "@send", session_input_id: null } })] }, 150);
      b.think("Starting with the dead code.").call(read(1)).call(edit(2)).call(bash(3)).say(FINAL).end();
    }, { sends: "REPLAY_SEND" }),
    tape("one_message_turn", "OMP over Cursor: the turn is one assistant message saved when it ends. Thoughts and calls reach the page only as live frames, and each call start saves a hidden bookkeeping row the page never draws (an ingest that serves nothing).", (b) => {
      const saved: Item[] = [];
      b.push({ kind: "activity", state: "thinking" }, 10);
      for (let i = 0; i < 3; i++) {
        const thought = `Weighing step ${i}: the config decides which repos the scan reads first.`;
        b.push({ kind: "preview", preview: { kind: "thinking", text: thought, timestamp: ts(b.clock) } }, 3_500);
        saved.push(row("system", b.clock, { interaction_kind: "provider_reasoning", item: { kind: "reasoning", visibility: "full" }, content_text: thought }));
        const callId = `replay-${nextId}`;
        const call = row("assistant", b.clock, { tool_name: "Bash", tool_input_json: { command: `cat config_${i}.yml` }, tool_call_id: callId, tool_call_state: "running", tool_intent: `Read scan config ${i}`, tool_intent_source: "authored" });
        b.push({ kind: "activity", state: "executing" }, 10);
        b.push({ kind: "preview", preview: toolPreview(call.event!, "running") }, 300);
        b.push({ kind: "ingest", items: [row("system", b.clock, { content_text: null })], served: false }, 3_500);
        b.push({ kind: "preview", preview: toolPreview(call.event!, "completed", `repos: ${i}`) }, 200);
        b.push({ kind: "activity", state: "thinking" }, 10);
        saved.push(
          { ...call, event: { ...call.event!, tool_call_state: "completed" } } as Item,
          row("tool", b.clock, { tool_name: "Bash", tool_call_id: callId, tool_output_text: `repos: ${i}`, tool_call_state: "completed" }),
        );
      }
      b.push({ kind: "ingest", items: [...saved, row("assistant", b.clock, { content_text: FINAL })] }).end();
    }, { provider: "omp" }),
    tape("omp_first_turn", "OMP over Cursor, a new session's first turn: OMP writes no session file until the turn ends, so the sent message stays a send and every thought and call comes from the live stream; then the whole turn, the message included, is saved at once.", (b) => {
      const text = "REPLAY_SEND review my work since Thursday";
      b.push({ kind: "send", text }, 900);
      const saved: Item[] = [row("user", b.clock, { content_text: text, input_origin: { authored_via: "longhouse", origin: "user", client_request_id: "@send", session_input_id: null } })];
      b.push({ kind: "activity", state: "thinking" }, 10);
      for (let i = 0; i < 3; i++) {
        const thought = `Checking source ${i}: the meeting notes say what was promised on Thursday.`;
        b.push({ kind: "preview", preview: { kind: "thinking", text: thought, timestamp: ts(b.clock) } }, 3_000);
        const callId = `${i}_tool_batch${i}`;
        const call = row("assistant", b.clock, { tool_name: "Bash", tool_input_json: { command: `notes ${i}` }, tool_call_id: callId, tool_call_state: "running", tool_intent: `Read meeting notes ${i}`, tool_intent_source: "authored" });
        b.push({ kind: "activity", state: "executing" }, 10);
        b.push({ kind: "preview", preview: toolPreview(call.event!, "running") }, 3_000);
        b.push({ kind: "preview", preview: toolPreview(call.event!, "completed", `notes ${i}`) }, 200);
        b.push({ kind: "activity", state: "thinking" }, 10);
        saved.push(
          row("system", b.clock, { interaction_kind: "provider_reasoning", item: { kind: "reasoning", visibility: "full" }, content_text: thought }),
          { ...call, event: { ...call.event!, tool_call_state: "completed" } } as Item,
          row("tool", b.clock, { tool_name: "Bash", tool_call_id: callId, tool_output_text: `notes ${i}`, tool_call_state: "completed" }),
        );
      }
      b.push({ kind: "ingest", items: [...saved, row("assistant", b.clock, { content_text: FINAL })] }).end();
    }, { provider: "omp", sends: "REPLAY_SEND" }),
    tape("omp_later_turn", "OMP over Cursor, a later turn: the session file exists, so OMP saves a trimmed start row for each call a moment after the stream names it, while thoughts and results stay live until the turn is saved at its end.", (b) => {
      const saved: Item[] = [];
      b.push({ kind: "activity", state: "thinking" }, 10);
      for (let i = 0; i < 3; i++) {
        const thought = `Comparing ticket ${i} with what the standup notes promised.`;
        b.push({ kind: "preview", preview: { kind: "thinking", text: thought, timestamp: ts(b.clock) } }, 2_500);
        const callId = `${i}_tool_later${i}`;
        const call = row("assistant", b.clock, { tool_name: "Bash", tool_input_json: { command: `tickets ${i}` }, tool_call_id: callId, tool_call_state: "running", tool_intent: `Read ticket ${i}`, tool_intent_source: "authored" });
        b.push({ kind: "activity", state: "executing" }, 10);
        b.push({ kind: "preview", preview: toolPreview(call.event!, "running") }, 600);
        b.push({ kind: "ingest", items: [row("assistant", b.clock, { tool_name: "Bash", tool_input_json: { command: `tickets ${i}` }, tool_call_id: callId, tool_call_state: "running", item: { kind: "tool_start" } })] }, 2_500);
        b.push({ kind: "preview", preview: toolPreview(call.event!, "completed", `ticket ${i}`) }, 200);
        b.push({ kind: "activity", state: "thinking" }, 10);
        saved.push(
          row("system", b.clock, { interaction_kind: "provider_reasoning", item: { kind: "reasoning", visibility: "full" }, content_text: thought }),
          { ...call, event: { ...call.event!, tool_call_state: "completed" } } as Item,
          row("tool", b.clock, { tool_name: "Bash", tool_call_id: callId, tool_output_text: `ticket ${i}`, tool_call_state: "completed" }),
        );
      }
      b.push({ kind: "ingest", items: [...saved, row("assistant", b.clock, { content_text: FINAL })] }).end();
    }, { provider: "omp" }),
    tape("reader_away", "The reader is up in the history while the agent works.", (b) => {
      for (let i = 0; i < 8; i++) b.think(`Thought ${i} about the layout.`).call(i % 2 ? edit(i) : bash(i));
      b.say(FINAL).end();
    }, { reader: "away" }),
  ];
}
