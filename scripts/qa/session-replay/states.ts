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

/** The host serves a shell call's literal command beside what the agent says it is for. */
const row = (role: string, at: number, over: Record<string, unknown>): Item => {
  const command = role === "assistant" ? (over.tool_input_json as { command?: string } | undefined)?.command : undefined;
  return projectionEvent(makeEvent(nextId++, role, ts(at), { ...(command ? { tool_target: command } : {}), ...over } as never), SESSION_ID);
};

const POOL = {
  command: "ssh -o ConnectTimeout=15 cube 'grep -vE \"^#|^$\" /usr/lib/udev/rules.d/64-btrfs.rules; udevadm info /dev/sda1 | grep SYSTEMD_READY'\nsudo systemctl start mnt-storage.mount",
  description: "Allow the single-drive pool to mount, then restart its services",
  timeout: 400_000,
};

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

type WorkerStep = { think: string } | { call: string; holdMs?: number } | { report: string };

/** Workers that each write a transcript of their own, as the page follows them. */
class Team {
  private readonly members = new Map<string, { title: string; startedAt: number; lastAt: number; calls: number; done: boolean; rows: Item[] }>();
  constructor(private readonly b: Builder) {}

  private publish(wrote: string[], advance: number) {
    const children = [...this.members].map(([id, m]) => ({
      session_id: id, provider_session_id: id, parent_session_id: SESSION_ID, parent_tool_call_id: null, provider: "antigravity", run_id: null,
      description: m.title, title: m.title, finished: m.done, live_status: m.done ? null : "running",
      started_at: ts(m.startedAt), last_activity_at: ts(m.lastAt), ended_at: m.done ? ts(m.lastAt) : null, duration_ms: m.done ? m.lastAt - m.startedAt : null,
      user_messages: 1, assistant_messages: 1, tool_calls: m.calls, first_user_message_preview: null, last_visible_text_preview: null, metadata: {},
    }));
    this.b.push({ kind: "workers", children, transcripts: Object.fromEntries([...this.members].map(([id, m]) => [id, [...m.rows]])), wrote }, advance);
  }

  private waits() {
    const agents = [...this.members].filter(([, m]) => !m.done).map(([id]) => id);
    this.b.push({ kind: "activity", state: "thinking", agents, waitsOnAgents: agents.length > 0 }, 30);
  }

  start(...titles: string[]) {
    for (const title of titles) this.members.set(`worker-${this.members.size + 1}`, { title, startedAt: this.b.clock, lastAt: this.b.clock, calls: 0, done: false, rows: [] });
    this.publish([], 20);
    this.waits();
    return this;
  }

  write(id: string, step: WorkerStep, advance = 250) {
    const m = this.members.get(id)!;
    m.lastAt = this.b.clock;
    if ("think" in step) m.rows.push(row("system", this.b.clock, { interaction_kind: "provider_reasoning", item: { kind: "reasoning", visibility: "full" }, content_text: step.think }));
    if ("report" in step) {
      m.rows.push(row("assistant", this.b.clock, { content_text: step.report }));
      m.done = true;
    }
    if ("call" in step) {
      m.calls += 1;
      const id_ = `${id}-${m.calls}`;
      const call = row("assistant", this.b.clock, { tool_name: "Bash", tool_input_json: { command: "make check", description: step.call }, tool_call_id: id_, tool_call_state: "running", tool_intent: step.call, tool_intent_source: "authored" });
      m.rows.push(call);
      this.publish([id], step.holdMs ?? 300);
      m.lastAt = this.b.clock;
      m.rows[m.rows.length - 1] = { ...call, event: { ...call.event!, tool_call_state: "completed" } } as Item;
      m.rows.push(row("tool", this.b.clock, { tool_name: "Bash", tool_call_id: id_, tool_output_text: "ok", tool_call_state: "completed" }));
    }
    this.publish([id], advance);
    if (m.done) this.waits();
    return this;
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
  const contract = readFileSync(path.join(REPO, "schemas/session_state_contract.yml"), "utf8");
  const block = /^\s*primary_keys:\s*\n((?:\s*-\s*[a-z_]+\s*\n)+)/m.exec(contract)?.[1];
  const keys = [...(block ?? "").matchAll(/-\s*([a-z_]+)/g)].map((m) => m[1]);
  if (keys.length === 0) throw new Error("primary_keys not found in schemas/session_state_contract.yml");
  return keys;
}

interface OmpTurnSpec {
  /** What call `i` reads: its command is `cat <name>`, its intent `Read <name>`, its output `<name> read`. */
  name: (i: number) => string;
  thought: (i: number) => string;
  /** How long each thought and each call start stand before the next frame. */
  thinkMs: number;
  startMs: number;
  /** What OMP saves while a call runs: nothing, a row the host serves nothing for, or a trimmed start row. */
  midCall?: "hidden" | "tool_start";
  midMs?: number;
  /** Runs before step `i`. */
  before?: (i: number) => void;
}

/**
 * Three thought-and-call steps of an OMP over Cursor turn: every thought and call reaches the page as a live frame,
 * and the whole turn (`saved` first) is saved in one ingest when it ends.
 */
function ompTurn(b: Builder, spec: OmpTurnSpec, saved: Item[] = []) {
  b.push({ kind: "activity", state: "thinking" }, 10);
  for (let i = 0; i < 3; i++) {
    spec.before?.(i);
    const thought = spec.thought(i);
    b.push({ kind: "preview", preview: { kind: "thinking", text: thought, timestamp: ts(b.clock) } }, spec.thinkMs);
    const callId = `${i}_tool_replay${nextId}`;
    const input = { command: `cat ${spec.name(i)}` };
    const call = row("assistant", b.clock, { tool_name: "Bash", tool_input_json: input, tool_call_id: callId, tool_call_state: "running", tool_intent: `Read ${spec.name(i)}`, tool_intent_source: "authored" });
    b.push({ kind: "activity", state: "executing" }, 10);
    b.push({ kind: "preview", preview: toolPreview(call.event!, "running") }, spec.startMs);
    if (spec.midCall === "hidden") b.push({ kind: "ingest", items: [row("system", b.clock, { content_text: null })], served: false }, spec.midMs);
    if (spec.midCall === "tool_start") {
      b.push({ kind: "ingest", items: [row("assistant", b.clock, { tool_name: "Bash", tool_input_json: input, tool_call_id: callId, tool_call_state: "running", item: { kind: "tool_start" } })] }, spec.midMs);
    }
    const output = `${spec.name(i)} read`;
    b.push({ kind: "preview", preview: toolPreview(call.event!, "completed", output) }, 200);
    b.push({ kind: "activity", state: "thinking" }, 10);
    saved.push(
      row("system", b.clock, { interaction_kind: "provider_reasoning", item: { kind: "reasoning", visibility: "full" }, content_text: thought }),
      { ...call, event: { ...call.event!, tool_call_state: "completed" } } as Item,
      row("tool", b.clock, { tool_name: "Bash", tool_call_id: callId, tool_output_text: output, tool_call_state: "completed" }),
    );
  }
  b.push({ kind: "ingest", items: [...saved, row("assistant", b.clock, { content_text: FINAL })] }).end();
}

const FINAL = "Done. Every file in the list is updated and the tests pass.\n\nTwo follow-ups are worth a look when you have time.";

function steerMidReply(b: Builder, steerSaved: "before its answer" | "while its answer streams" = "before its answer") {
  const sent = "REPLAY_SEND also check that the fixtures are current";
  const first = "I read the config first: it names three repos, and the scan reads them in the order listed there.";
  const second = "Now the tests. The scan covers every repo the config names, and each fixture matches the repo it stands for.";
  const answer = "The fixtures are current: each one was regenerated after the last schema change.";
  b.think("Reading the config before the tests.");
  // The stream numbers each message's frames from 1, so both replies arrive as event 1.
  b.push({ kind: "preview", preview: { kind: "reply", text: first.slice(0, 40), timestamp: ts(b.clock), event_id: 1 } }, 70);
  b.push({ kind: "preview", preview: { kind: "reply", text: first, timestamp: ts(b.clock), event_id: 2 } }, 70);
  const firstSaved = row("assistant", b.clock, { content_text: first });
  const call = row("assistant", b.clock + 10, { tool_name: "Read", tool_input_json: { file_path: "/repo/tests/fixtures.ts" }, tool_call_id: "replay-steer-read", tool_call_state: "completed" });
  const result = row("tool", b.clock + 200, { tool_name: "Read", tool_call_id: "replay-steer-read", tool_output_text: "fixtures", tool_call_state: "completed" });
  b.push({ kind: "preview", preview: toolPreview(call.event!, "running") }, 200);
  b.push({ kind: "preview", preview: toolPreview(call.event!, "completed", "fixtures") }, 100);
  b.push({ kind: "preview", preview: { kind: "reply", text: second.slice(0, 30), timestamp: ts(b.clock), event_id: 1 } }, 150);
  // The first reply, the call and its result land while the second reply streams.
  b.push({ kind: "ingest", items: [firstSaved, call, result] }, 200);
  b.push({ kind: "preview", preview: { kind: "reply", text: second.slice(0, 60), timestamp: ts(b.clock), event_id: 2 } }, 150);
  b.push({ kind: "send", text: sent }, 900);
  b.push({ kind: "preview", preview: { kind: "reply", text: second, timestamp: ts(b.clock), event_id: 3 } }, 300);
  b.push({ kind: "ingest", items: [row("assistant", b.clock, { content_text: second })] }, 300);
  const steer: Step = { kind: "ingest", items: [row("user", b.clock, { content_text: sent, input_origin: { authored_via: "longhouse", origin: "user", client_request_id: "@send", session_input_id: null } })] };
  if (steerSaved === "before its answer") b.push(steer, 300);
  else {
    b.push({ kind: "preview", preview: { kind: "reply", text: answer.slice(0, 45), timestamp: ts(b.clock + 10) } }, 300);
    b.push(steer, 300);
  }
  b.say(answer).end();
}

/**
 * A long turn with a send above it that has no transcript row of its own. The page loses the send's place twice, so
 * its row goes to the end and back.
 */
function sendChangesPlace(): { before: Item[]; build: (b: Builder) => void } {
  const long = (what: string) => Array.from({ length: 9 }, (_, i) => `${what}, part ${i + 1}: the fares, the dates and the seats all match what the search showed.`).join("\n\n");
  const before = [0, 1, 2].flatMap((i) => [
    row("user", -90_000 + i * 20_000, { content_text: `Earlier question ${i}` }),
    row("assistant", -80_000 + i * 20_000, { content_text: long(`Earlier answer ${i}`) }),
  ]);
  const turn = [row("user", -20_000, { content_text: "Check this one too" }), row("assistant", -10_000, { content_text: long("The check") })];
  const send = (placement: "anchored" | "tail"): Item => ({
    kind: "input", session_id: SESSION_ID, timestamp: ts(-21_000), placement,
    input: { id: null, live_input_id: "lost", client_request_id: "lost", durable_event_id: null, origin: "user", text: "A send with no row of its own", intent: "auto", status: "delivered", disposition: "accepted", delivery_status: "delivered", last_error: null, created_at: ts(-21_000), attachments: [], turn: null },
  } as unknown as Item);
  return {
    before: [...before, send("anchored"), ...turn],
    build: (b) => {
      for (let i = 0; i < 2; i++) {
        b.push({ kind: "workspace_snapshot", items: [...before, ...turn, send("tail")] }, 700);
        b.push({ kind: "workspace_snapshot", items: [...before, send("anchored"), ...turn] }, 700);
      }
      b.push({ kind: "workspace_snapshot", items: [...before, ...turn, send("tail")] }, 700).end();
    },
  };
}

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
    tape("near_timeout", "A long command, 8 seconds from its declared timeout.", (b) => {
      const call = (over: Record<string, unknown>) => row("assistant", b.clock - 392_000, { tool_name: "Bash", tool_input_json: POOL, tool_call_id: "replay-pool", tool_intent: POOL.description, tool_intent_source: "authored", ...over });
      b.call(bash(1)).push({ kind: "activity", state: "executing" }, 10).push({ kind: "ingest", items: [call({ tool_call_state: "running" })] }, 3_000);
      b.push({ kind: "ingest", items: [row("tool", b.clock, { tool_name: "Bash", tool_call_id: "replay-pool", tool_output_text: "ok", tool_call_state: "completed" })] }, 100).say(FINAL).end();
    }),
    tape("background_command", "A command moves to the background; the agent works on, then stops to wait for it.", (b) => {
      const call = row("assistant", b.clock, { tool_name: "Bash", tool_input_json: POOL, tool_call_id: "replay-pool", tool_call_state: "running", tool_intent: POOL.description, tool_intent_source: "authored" });
      b.push({ kind: "activity", state: "executing" }, 10).push({ kind: "ingest", items: [call] }, 600);
      b.push({ kind: "ingest", items: [
        { ...call, event: { ...call.event!, tool_call_state: "completed", background_task_id: "b1" } } as Item,
        row("tool", b.clock, { tool_name: "Bash", tool_call_id: "replay-pool", tool_output_text: "Command running in background with ID: b1", tool_call_state: "completed" }),
      ] }, 50);
      b.push({ kind: "activity", state: "thinking" }, 2_500).push({ kind: "activity", state: "thinking", waitsOn: { id: "b1", description: POOL.description } }, 3_000);
      b.push({ kind: "activity", state: "thinking" }, 200).say(FINAL).end();
    }),
    tape("subagents", "Three workers start, run and finish; the agent waits on them.", (b) => {
      b.call(read(1)).push({ kind: "activity", state: "executing", headline: "Waiting on 3 agents", agents: ["Audit web", "Audit iOS", "Audit server"] }, 500);
      b.push({ kind: "activity", state: "executing", headline: "Waiting on 1 agent", agents: ["Audit server"] }, 400);
      b.push({ kind: "activity", state: "thinking", agents: [] }, 200).say(FINAL).end();
    }),
    tape("subagent_branches", "Three workers write transcripts of their own. Each branch shows its worker's thoughts and calls; one that is back shows its answer, and its room goes to what the agent writes next, so the page never moves back down.", (b) => {
      b.call(read(1));
      const team = new Team(b).start("Import tester", "Index auditor", "Changelog drafter");
      team.write("worker-1", { think: "The importer has no test for an empty file. I will write that one first, then the one with a byte order mark." }, 100);
      for (let i = 1; i <= 4; i++) {
        team.write("worker-1", { call: `Run import case ${i}` }, 60).write("worker-2", { call: `Read index file ${i}` }, 60).write("worker-3", { call: `Read commit ${i}` }, 60);
      }
      team.write("worker-2", { think: "Three callers build their own query, so the cache never matches." }, 100);
      team.write("worker-3", { report: "The draft has 14 entries in three groups. Two commits have no description, so they are listed as open questions at the end." }, 900);
      team.write("worker-1", { call: "Run the whole import suite", holdMs: 900 }, 200);
      b.say("The changelog draft is in. Waiting for the other two.");
      team.write("worker-1", { report: "Both cases are covered and the suite passes." }, 700);
      team.write("worker-2", { report: "One helper now builds every query." }, 700);
      b.think("All three are back. Putting the results together.").call(bash(2)).call(bash(3));
      // Long enough to use up the room the agents leave: past a third of the view
      // the page drops what is left (heldSpace.ts), and how tall a tail grew
      // depends on timing.
      b.say("All three parts are in.\n\nThe importer now has a test for an empty file and one for a byte order mark, and the suite passes.\n\nThe index had three callers that each built their own query. One helper builds it now, so the cache matches.\n\nThe changelog draft has 14 entries. Two need a description from you.\n\nThe two are the commits with no description. I listed them as open questions at the end of the draft, with the files each one touched, so you can tell what they were for.\n\nNothing is committed yet. Read the draft first, then tell me whether the new tests and the query helper should go in together or apart.").end();
    }, { provider: "antigravity" }),
    tape("subagent_crowd", "Nine workers get one line each; one that is back gives its place to the next still working.", (b) => {
      b.call(read(1));
      const team = new Team(b).start("Alpha check", "Beta check").start("Gamma check", "Delta check", "Epsilon check", "Zeta check", "Eta check", "Theta check", "Iota check");
      for (let i = 1; i <= 9; i++) team.write(`worker-${i}`, { call: `Look at part ${i}`, holdMs: 80 }, 40);
      for (let i = 1; i <= 9; i++) team.write(`worker-${i}`, { report: `Part ${i} is fine.` }, 160);
      b.call(bash(2)).say(FINAL).end();
    }, { provider: "antigravity" }),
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
    tape("saved_rows_after_reply", "A saved row reaches the page after the reply started streaming (the stream is instant, the read is not): it goes in above the reply, which holds its place in the space the finished work left.", (b) => {
      for (let i = 1; i <= 6; i++) b.call(bash(i));
      b.push({ kind: "ingest", items: [row("assistant", b.clock, { content_text: "One more check before I write this up." })] }, 10);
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
      ompTurn(b, { name: (i) => `scan config ${i}`, thought: (i) => `Weighing step ${i}: the config decides which repos the scan reads first.`, thinkMs: 3_500, startMs: 300, midCall: "hidden", midMs: 3_500 });
    }, { provider: "omp" }),
    tape("omp_first_turn", "OMP over Cursor, a new session's first turn: OMP writes no session file until the turn ends, so the sent message stays a send and every thought and call comes from the live stream; then the whole turn, the message included, is saved at once.", (b) => {
      const text = "REPLAY_SEND review my work since Thursday";
      b.push({ kind: "send", text }, 900);
      const sent = row("user", b.clock, { content_text: text, input_origin: { authored_via: "longhouse", origin: "user", client_request_id: "@send", session_input_id: null } });
      ompTurn(b, { name: (i) => `meeting notes ${i}`, thought: (i) => `Checking source ${i}: the meeting notes say what was promised on Thursday.`, thinkMs: 3_000, startMs: 3_000 }, [sent]);
    }, { provider: "omp", sends: "REPLAY_SEND" }),
    tape("omp_later_turn", "OMP over Cursor, a later turn: the session file exists, so OMP saves a trimmed start row for each call a moment after the stream names it, while thoughts and results stay live until the turn is saved at its end.", (b) => {
      ompTurn(b, { name: (i) => `ticket ${i}`, thought: (i) => `Comparing ticket ${i} with what the standup notes promised.`, thinkMs: 2_500, startMs: 600, midCall: "tool_start", midMs: 2_500 });
    }, { provider: "omp" }),
    tape("steer_waits_for_agent", "OMP over Cursor (session 830d8dd0, 2026-12-22): two calls are live and saved as starts, the owner steers, and the turn goes on without reading it. The turn is saved at its end, then the steer enters the conversation, then the agent answers it. The steer waits below all of that work and locks where it was read.", (b) => {
      const text = "REPLAY_SEND is the assignee supposed to be me";
      ompTurn(b, {
        name: (i) => `catalog ${i}`, thought: (i) => `Checking catalog ${i} before launching the run it describes.`, thinkMs: 900, startMs: 300, midCall: "tool_start", midMs: 900,
        before: (i) => { if (i === 2) b.push({ kind: "send", text }, 1_500); },
      });
      b.push({ kind: "activity", state: "thinking" }, 10);
      b.push({ kind: "ingest", items: [row("user", b.clock, { content_text: text, input_origin: { authored_via: "longhouse", origin: "user", client_request_id: "@send", session_input_id: null } })] }, 600);
      b.push({ kind: "ingest", items: [row("assistant", b.clock, { content_text: "Yes, both the assignee and the reporter should be you." })] }, 300).end();
    }, { provider: "omp", sends: "REPLAY_SEND", steers: true }),
    tape("steer_mid_reply", "Claude Helm: two replies stream around a quick call, each numbered from 1 by the stream, and the first is saved only after the second started; the owner steers while the second streams, the reply is saved, then the steer, as a provider delivers a steer after the message it interrupts.", steerMidReply, { sends: "REPLAY_SEND" }),
    // A read slower than the gap between the saved steer and its answer: the answer is drawn first and must hold still.
    tape("steer_mid_reply_slow_reads", "steer_mid_reply from a host that takes 400 ms to answer a read, so the answer starts streaming before the page holds the saved steer.", steerMidReply, { sends: "REPLAY_SEND", fetchMs: 400 }),
    tape("steer_mid_reply_saved_late", "steer_mid_reply where the host saves the steer while its answer already streams: the steer goes in above the answer, which holds still.", (b) => steerMidReply(b, "while its answer streams"), { sends: "REPLAY_SEND" }),
    tape("reply_saved_differently", "Antigravity: the saved reply is stamped when its step started, before the stream's first frame, and breaks a line the live text ran together (Codex joins a message's parts that way); it must replace the live reply, not sit beside it.", (b) => {
      const live = "The overnight deploy went cleanly and the tenant came back in four seconds.Nothing else changed.";
      const saved = "The overnight deploy went cleanly and the tenant came back in four seconds.\n\nNothing else changed.";
      b.think("Checking the deploy log.");
      const started = b.clock;
      b.push({ kind: "activity", state: "thinking" }, 400);
      for (const part of [0.4, 0.8, 1]) b.push({ kind: "preview", preview: { kind: "reply", text: live.slice(0, Math.ceil(live.length * part)), timestamp: ts(b.clock) } }, 120);
      b.push({ kind: "ingest", items: [row("assistant", started, { content_text: saved })] }, 300);
      b.end();
    }, { provider: "antigravity" }),
    ...Object.entries({ reader_header: 1100, reader_header_phone: 390, reader_header_sidebar: 1440 }).map(([name, width]) =>
      tape(name, "Usage and a sync warning arrive while typing, survive a state update, then clear.", (b) => {
        b.push({ kind: "draft", text: "First line\nSecond line\nThird line" }, 300);
        b.push({ kind: "header", usage: true }, 850);
        b.push({ kind: "state_delta" }, 450);
        b.push({ kind: "header", usage: false }, 850);
        b.push({ kind: "draft", text: "" }, 300);
        b.say(FINAL).end();
      }, { reader: "away", dockMayGrow: true, viewport: { width, height: 900 } })),
    (() => {
      const { before, build } = sendChangesPlace();
      return tape("send_changes_place", "A send goes from above a long reply to the end and back, twice. Its row moves; the page never goes blank to hold the rows it passed.", build, { before, rowsMove: true });
    })(),
    tape("reader_away", "The reader is up in the history while the agent works.", (b) => {
      for (let i = 0; i < 8; i++) b.think(`Thought ${i} about the layout.`).call(i % 2 ? edit(i) : bash(i));
      b.say(FINAL).end();
    }, { reader: "away" }),
  ];
}
