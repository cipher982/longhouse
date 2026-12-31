import { beforeEach, describe, expect, it, vi } from "vitest";
import type { AgentEvent, AgentSessionProjectionItem } from "@/shared/api/agents";
import { applyReturnContext, readingMemory, renderTranscript, resetTranscriptStateForTesting } from "../render";
import { setStickToBottom } from "../scroll";
import type { OverlayRow, TranscriptPayload, TranscriptWork } from "../types";
import type { Worker } from "@/shared/session/model/agentWave";
import { servedShellText } from "@/shared/test/servedCallText";

function ev(partial: Partial<AgentEvent> & { id: number; role: string }): AgentSessionProjectionItem {
  const event = {
    content_text: null,
    tool_input_json: null,
    tool_output_text: null,
    tool_call_id: null,
    timestamp: `2026-11-15T10:00:${String(partial.id).padStart(2, "0")}Z`,
    in_active_context: true,
    ...partial,
  } as AgentEvent;
  return { kind: "event", event, timestamp: event.timestamp } as unknown as AgentSessionProjectionItem;
}

/** Rows of work are built when their stack opens; these tests are about the rows. */
function openStacks() {
  for (const stack of document.querySelectorAll<HTMLDetailsElement>("details.steps:not([open])")) {
    stack.open = true;
    stack.dispatchEvent(new Event("toggle"));
  }
}

let sequence = 0;
function render(payload: TranscriptPayload) {
  sequence += 1;
  const bytes = new TextEncoder().encode(JSON.stringify(payload));
  const base64 = btoa(Array.from(bytes, (byte) => String.fromCharCode(byte)).join(""));
  const metrics = renderTranscript(base64, true, sequence, "snapshot");
  openStacks();
  return metrics;
}

const root = () => document.getElementById("root")!;

beforeEach(() => {
  document.body.innerHTML = '<main id="root"></main>';
  resetTranscriptStateForTesting();
  vi.spyOn(window, "scrollTo").mockImplementation(() => {});
});

const narrated = [
  ev({ id: 1, role: "user", content_text: "check the build" }),
  ev({ id: 2, role: "assistant", content_text: "Looking at the CI log first.", message_phase: "commentary" }),
  ev({ id: 3, role: "assistant", tool_name: "Bash", tool_call_id: "a", tool_call_state: "completed",
    tool_input_json: { command: "gh run list", description: "List recent CI runs" }, ...servedShellText({ command: "gh run list", description: "List recent CI runs" }) }),
  ev({ id: 4, role: "tool", tool_call_id: "a", tool_output_text: "ok", tool_call_state: "completed" }),
  ev({ id: 5, role: "assistant", content_text: "The build is green.", message_phase: "final_answer" }),
];

describe("renderTranscript with a served projection", () => {
  it("builds rows in the document and reports the last one", () => {
    const metrics = render({ projection: { items: narrated } });
    expect(metrics.row_count).toBe(4);
    expect(metrics.latest_item_id).toBe("prose:5");
    expect(root().children).toHaveLength(4);
  });

  it("renders the steps under commentary as dim trailing lines, with no commentary chip", () => {
    render({ projection: { items: narrated } });
    const trail = root().querySelectorAll("details.trail");
    expect(trail).toHaveLength(1);
    expect(trail[0].querySelector(".tool-subtitle")?.textContent).toBe("List recent CI runs");
    expect(trail[0].querySelector(".tool-title")).toBeNull();
    expect(root().querySelector(".phase-badge")).toBeNull();
    const finalAnswer = root().querySelector(".message.assistant:not(.commentary)");
    expect(finalAnswer?.textContent).toContain("The build is green.");
  });

  describe("the live line", () => {
    const work = { working: true, waiting: false, turnStartedAt: "2026-11-15T10:00:01Z" };
    const line = () => root().querySelector<HTMLElement>('[data-testid="session-live-line"]')!;
    const running = ev({ id: 6, role: "assistant", tool_name: "Bash", tool_call_id: "b", tool_call_state: "running",
      tool_input_json: { command: "make bench", description: "Run the benchmark" }, ...servedShellText({ command: "make bench", description: "Run the benchmark" }) });

    it("closes an open session's transcript, at rest too, and is no row of it", () => {
      const metrics = render({ projection: { items: narrated, work: { ...work, working: false } } });
      expect(line().dataset.step).toBe("rest");
      expect(root().lastElementChild).toBe(line());
      expect(metrics.latest_item_id).toBe("prose:5");
      expect(metrics.row_count).toBe(4);
      render({ projection: { items: narrated } });
      expect(line()).toBeNull();
    });

    it("says what the running command is for, opens to the command, and no row repeats it", () => {
      render({ projection: { items: [...narrated.slice(0, 2), running], work } });
      expect(line().dataset.step).toBe("tool");
      expect(line().querySelector(".live-text")!.textContent).toBe("Run the benchmark");
      expect(line().querySelector(".live-prompt")).toBeNull();
      expect(line().querySelector(".live-body")!.textContent).toContain("$ make bench");
      expect(root().querySelector("details.steps")).toBeNull();
    });

    describe("with subagents at work", () => {
      const agent = (n: number, over: Partial<Worker> = {}): Worker => ({
        key: `task:${n}`, sessionId: `child-${n}`, nativeId: `${n}`, title: `Agent ${n}`, depth: 0, status: "running", calls: 2,
        startedAt: new Date(Date.now() - 125_000).toISOString(), ...over,
      });
      const turnStartedAt = new Date(Date.now() - 200_000).toISOString();
      const waits = (agents: Worker[], over: Partial<TranscriptWork> = {}) => ({ ...work, turnStartedAt, working: false, waiting: true, agents, ...over });
      const rows = () => [...line().querySelectorAll<HTMLElement>('[data-testid="subagent-row"]')];
      const head = (row: HTMLElement) => row.querySelector(".agent-head")!.textContent;
      const theirs = (id: number, over: Partial<AgentEvent>) => ({ ...ev({ id: 900 + id, role: "assistant", ...over }), session_id: "child-1" });

      it("gives each a branch with its clock, says a state only when it is not plainly working, and links only a transcript that arrived", () => {
        render({ projection: { items: narrated, work: waits([agent(1), agent(2, { status: "waiting", waitingOn: { timer: 1 }, sessionId: null })]) } });
        expect(line().querySelector(".live-text")!.textContent).toBe("Waiting on 2 subagents");
        expect(line().querySelector(".live-line .live-note")).toBeNull();
        expect(rows().map(head)).toEqual([expect.stringMatching(/^Agent 1working2:0\d$/), expect.stringMatching(/^Agent 2waiting on a timer2:0\d$/)]);
        expect(rows().map((row) => row.dataset.subagentSession)).toEqual(["child-1", undefined]);
        const postMessage = vi.fn();
        vi.stubGlobal("webkit", { messageHandlers: { longhouse: { postMessage } } });
        rows()[0].click();
        expect(postMessage).toHaveBeenCalledWith(expect.objectContaining({ type: "openSubagent", sessionId: "child-1" }));
        vi.unstubAllGlobals();
      });

      it("shows what one thinks and does from its own rows, then its answer", () => {
        // jsdom lays nothing out, and a tail with no height holds no answer.
        const tall = vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockImplementation(function (this: HTMLElement) {
          return this.classList.contains("agent-tail") ? 80 : 0;
        });
        const thought = theirs(1, { role: "system", interaction_kind: "provider_reasoning", content_text: "The header has no test." });
        const call = theirs(2, { tool_name: "Bash", tool_call_id: "x", tool_call_state: "running", tool_intent: "Run the importer tests", tool_intent_source: "authored" });
        render({ projection: { items: narrated, work: waits([agent(1), agent(2)]), agentTails: { "child-1": [thought, call] } } });
        const tail = () => rows()[0].querySelector(".agent-tail")!;
        expect(tail().querySelector(".agent-said")!.textContent).toBe("The header has no test.");
        expect(tail().querySelector(".agent-call.is-running")!.textContent).toMatch(/^Run the importer tests/);
        const answer = theirs(3, { content_text: "Both cases pass." });
        render({ projection: { items: narrated, work: waits([agent(1, { status: "finished" as Worker["status"], durationMs: 90_000 }), agent(2)]), agentTails: { "child-1": [thought, call, answer] } } });
        expect(line().querySelector(".live-line .live-note")!.textContent).toBe("1 back");
        expect(head(rows()[0])).toBe("Agent 1reported back1m 30s");
        expect(tail().textContent).toBe("Both cases pass.");
        tall.mockRestore();
      });

      it("says the answer of one that is back before its tail showed anything in its line", () => {
        render({ projection: { items: narrated, work: waits([agent(1), agent(2)]) } });
        const answer = theirs(3, { content_text: "Both cases pass." });
        render({ projection: { items: narrated, work: waits([agent(1, { status: "finished" as Worker["status"] }), agent(2)]), agentTails: { "child-1": [answer] } } });
        expect(rows()[0].querySelector(".agent-tail")).toBeNull();
        expect(rows()[0].querySelector(".agent-step")!.textContent).toBe("Both cases pass.");
      });

      it("says the answer in the line of one that was put back to work and is back before its next tail drew", () => {
        // Each row stands 30 px and a tail 20 of them, so a third row takes the room of a closing tail.
        const isRow = (el: HTMLElement) => el.tagName === "LI" && el.classList.contains("agent");
        const spies = [
          vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockImplementation(function (this: HTMLElement) {
            if (this.classList.contains("live-agents")) return parseFloat(this.style.minHeight) || 30 * this.children.length;
            return this.classList.contains("agent-tail") ? 20 : isRow(this) ? 30 : 0;
          }),
          vi.spyOn(HTMLElement.prototype, "offsetTop", "get").mockImplementation(function (this: HTMLElement) {
            return isRow(this) ? 30 * [...this.parentElement!.children].indexOf(this) : 0;
          }),
        ];
        const show = (agents: Worker[], rowsOf: AgentEvent[]) =>
          render({ projection: { items: narrated, work: waits(agents), agentTails: rowsOf.length ? { "child-1": rowsOf } : {} } });
        const back = agent(1, { status: "finished" as Worker["status"] });
        const first = () => line().querySelector<HTMLElement>('.agent[data-key="task:1"]')!;
        const answer = theirs(3, { content_text: "Both cases pass." });
        show([agent(1), agent(2)], [answer]);
        expect(first().querySelector(".agent-tail")).not.toBeNull();
        show([back, agent(2), agent(3)], [answer]);
        show([agent(1), agent(2), agent(3)], []);
        show([back, agent(2), agent(3)], [answer]);
        expect(first().querySelector(".agent-tail")).toBeNull();
        expect(first().querySelector(".agent-step")!.textContent).toBe("Both cases pass.");
        spies.forEach((spy) => spy.mockRestore());
      });

      it("does not wait on one that is back while the parent's report still lists it", () => {
        const back = agent(1, { status: "finished" as Worker["status"] });
        const listed = { tasks: [{ id: "agent-1", status: "running", description: "Audit web" }], registryObservedAt: "2026-11-15T10:02:00Z" };
        render({ projection: { items: narrated, work: waits([agent(1)]) } });
        render({ projection: { items: narrated, work: waits([back], listed) } });
        expect(line().querySelector(".live-text")!.textContent).toBe("Subagents are back");
        expect(line().querySelector(".live-line .live-note")).toBeNull();
      });

      it("keeps the agent's own step above the list, outside its disclosure", () => {
        render({ projection: { items: [...narrated.slice(0, 2), running], work: { ...work, agents: [agent(1)] } } });
        expect(line().querySelector(".live-text")!.textContent).toBe("Run the benchmark");
        expect(rows()).toHaveLength(1);
        expect(rows()[0].closest("details")).toBeNull();
      });

      it("counts them at rest, where a message sent now still starts the agent's work", () => {
        const overlay: OverlayRow[] = [{ row: { id: "sent-beside-agents", kind: "submitted", body: "also the docs" }, createdAtMs: Date.parse("2026-11-15T10:01:00Z"), phase: "queued" }];
        const projection = { items: narrated, overlay, work: { ...work, working: false, agents: [agent(1)] } };
        render({ projection: { ...projection, overlay: [] } });
        render({ projection });
        expect(line().dataset.step).toBe("rest");
        expect(line().querySelector(".live-text")!.textContent).toBe("1 subagent running");
        expect(root().lastElementChild).toBe(line());
      });

      it("holds a wide fan-out to six rows until asked, and stays open through an update", () => {
        const show = (count: number) => render({ projection: { items: narrated, work: waits(Array.from({ length: count }, (_, i) => agent(i + 1, { step: `Step ${i}` }))) } });
        show(7);
        expect(rows()).toHaveLength(7);
        show(12);
        const more = line().querySelector<HTMLElement>("[data-show-agents]")!;
        expect(more.textContent).toBe("6 more working");
        expect(rows()).toHaveLength(6);
        more.click();
        expect(rows()).toHaveLength(12);
        show(13);
        expect(rows()).toHaveLength(13);
      });
    });

    it("draws `$` before a command nobody described", () => {
      const bare = { ...running, event: { ...running.event!, ...servedShellText({ command: "make bench" }) } };
      render({ projection: { items: [narrated[0], bare], work } });
      expect(line().querySelector(".live-prompt")!.textContent).toBe("$");
      expect(line().querySelector(".live-text.is-command")!.textContent).toBe("make bench");
    });

    it("stands above a message sent while the agent works, whatever its receipt says next, and below one sent at rest", () => {
      const overlay = (id: string, phase: string): OverlayRow[] => [
        { row: { id, kind: "submitted", body: "also the docs" }, createdAtMs: Date.parse("2026-11-15T10:01:00Z"), phase },
      ];
      render({ projection: { items: narrated, work } });
      for (const phase of ["submitting", "queued", "working"]) {
        render({ projection: { items: narrated, work, overlay: overlay("submitted:1", phase) } });
        expect(line().nextElementSibling?.textContent).toContain("also the docs");
      }
      render({ projection: { items: narrated, work: { ...work, working: false } } });
      for (const working of [false, true]) {
        render({ projection: { items: narrated, work: { ...work, working }, overlay: overlay("submitted:2", "submitting") } });
        expect(line().previousElementSibling?.textContent).toContain("also the docs");
      }
    });

    it("keeps a command that moved to the background marked as running", () => {
      const moved = { ...narrated[2], event: { ...narrated[2].event!, background_task_id: "b1" } };
      const projection = { items: [narrated[0], moved, narrated[3]], work: { ...work, tasks: [{ id: "b1", status: "running" }], registryObservedAt: "2026-11-15T10:02:00Z" } };
      render({ projection });
      expect(line().dataset.step).toBe("thinking");
      expect(root().querySelector("details.steps")!.textContent).toContain("1 running");
      render({ projection: { ...projection, work: { ...projection.work, working: false, waiting: true } } });
      expect(line().dataset.step).toBe("background");
      expect(line().querySelector(".live-text")!.textContent).toBe("List recent CI runs");
    });
  });

  describe("rows native owns", () => {
    const inputItem = (id: string, placement: "anchored" | "tail", createdAt = "2026-11-15T09:59:00Z") =>
      ({
        kind: "input",
        session_id: "s",
        timestamp: createdAt,
        placement,
        input: { client_request_id: id, text: id, intent: "auto", status: "delivered", created_at: createdAt },
      }) as unknown as AgentSessionProjectionItem;
    const sent = (id: string, body: string, inputId?: string): OverlayRow => ({
      row: { id, kind: "submitted", role: "user", body, status: "sent" },
      inputId,
      createdAtMs: 0,
      phase: "sent",
    });
    const order = () =>
      Array.from(root().children).map((n) =>
        n.classList.contains("submitted")
          ? `sent:${n.querySelector(".bubble")?.textContent}`
          : n.classList.contains("steps")
            ? "steps"
            : "message",
      );

    it("stand where the server placed their input, not by the clock", () => {
      // Sent before every row by the clock; the server put it after the commentary.
      const items = [...narrated.slice(0, 2), inputItem("crid-mid", "anchored"), ...narrated.slice(2)];
      render({ projection: { items, overlay: [sent("input-1", "late"), sent("input-2", "mid", "crid-mid")] } });
      expect(order()).toEqual(["message", "message", "sent:mid", "steps", "message", "sent:late"]);
    });

    it("wait at the tail when the server keeps the input there or the page lacks it", () => {
      const items = [...narrated, inputItem("crid-tail", "tail")];
      render({
        projection: {
          items,
          overlay: [sent("input-1", "queued", "crid-tail"), sent("input-2", "older", "crid-unloaded")],
        },
      });
      // As on the web: a send with no server row (in flight) before one the server queued.
      expect(order()).toEqual(["message", "message", "steps", "message", "sent:older", "sent:queued"]);
    });

    it("keep a send the server holds at the tail below a live reply, and one it has no row for above it", () => {
      const asked = { ...ev({ id: 1, role: "user", content_text: "check the build" }), session_id: "a" } as AgentSessionProjectionItem;
      const live = {
        ...ev({ id: "synthetic:preview:9" as unknown as number, role: "assistant", content_text: "Streaming reply", event_origin: "live_provisional", timestamp: "2026-11-15T10:00:30Z" }),
        session_id: "a",
      } as AgentSessionProjectionItem;
      const steer = { ...inputItem("steer", "tail"), session_id: "a" } as AgentSessionProjectionItem;
      const unread = sent("input-unread", "unread steer");
      render({
        projection: {
          items: [asked, live, steer],
          overlay: [
            { ...sent("input-steer", "steer now", "steer"), phase: "working" },
            { ...sent("input-new", "new send"), phase: "working" },
            // A steer just sent: the agent has not read it, so it waits below.
            { ...unread, phase: "working", row: { ...unread.row, status: "working waitingForAgent" } },
          ],
        },
      });
      const texts = Array.from(root().children).map((n) => n.textContent ?? "");
      const at = (needle: string) => texts.findIndex((t) => t.includes(needle));
      expect(at("Streaming reply")).toBeGreaterThan(-1);
      expect(at("new send")).toBeLessThan(at("Streaming reply"));
      expect(at("steer now")).toBeGreaterThan(at("Streaming reply"));
      expect(at("unread steer")).toBeGreaterThan(at("Streaming reply"));
    });

    it("keep the server's order among inputs before the same row", () => {
      const items = [narrated[0], inputItem("b", "anchored", "2026-11-15T10:00:09Z"), inputItem("a", "anchored"), ...narrated.slice(1)];
      render({ projection: { items, overlay: [sent("input-a", "a", "a"), sent("input-b", "b", "b")] } });
      expect(order().slice(0, 3)).toEqual(["message", "sent:b", "sent:a"]);
    });
  });

  describe("a live reply", () => {
    const item = (id: number | string, text: string, session: string, live = false) =>
      ({ ...ev({ id: id as number, role: "assistant", content_text: text, ...(live ? { event_origin: "live_provisional", timestamp: "2026-11-15T10:00:30Z" } : {}) }), session_id: session }) as AgentSessionProjectionItem;
    const text = () => root().textContent ?? "";
    const asked = (session: string) => ({ ...ev({ id: 1, role: "user", content_text: "check the build" }), session_id: session }) as AgentSessionProjectionItem;

    it("stays until its saved row is drawn, then shows once", () => {
      render({ projection: { items: [asked("a"), item("synthetic:preview:9", "The build is green again.", "a", true)] } });
      expect(text()).toContain("The build is green again.");
      render({ projection: { items: [asked("a")] } });
      expect(text()).toContain("The build is green again.");
      render({ projection: { items: [asked("a"), item(2, "The build is green again.", "a")] } });
      expect(text().split("The build is green again.")).toHaveLength(2);
    });

    it("never follows the reader into another session", () => {
      render({ projection: { items: [asked("a"), item("synthetic:preview:9", "The build is green again.", "a", true)] } });
      render({ projection: { items: [asked("b")] } });
      expect(text()).not.toContain("The build is green again.");
    });

    it("shows the running call and what it prints, until its saved row does", () => {
      const event = (over: object) => ({ ...ev({ timestamp: "2026-11-15T10:00:30Z", ...over } as never), session_id: "a" }) as AgentSessionProjectionItem;
      const live = event({
        id: "synthetic:preview:9:call", role: "assistant", tool_name: "Bash", tool_call_id: "c", tool_call_state: "running",
        tool_intent: "Run the tests", tool_intent_source: "authored", tool_output_text: "ok 1\nok 2\nok 3", event_origin: "live_provisional",
      });
      const stack = () => root().querySelector("details.steps > summary")?.textContent?.replace(/\s+/g, " ").trim();
      const tail = () => root().querySelector(".running-output-tail")?.textContent;
      render({ projection: { items: [asked("a"), live] } });
      expect(stack()).toBe("1 action Run the tests 1 running");
      expect(tail()).toBe("ok 2\nok 3");
      // A quiet command sends nothing for minutes; it still runs, until the agent is known to rest.
      render({ projection: { items: [asked("a")] } });
      expect(stack()).toContain("1 running");
      render({ projection: { items: [asked("a")], atRest: true } });
      expect(stack()).not.toContain("running");
      expect(tail()).toBeUndefined();
      const saved = [
        event({ id: 2, role: "assistant", tool_name: "Bash", tool_call_id: "c", tool_call_state: "completed", tool_intent: "Run the tests", tool_intent_source: "authored" }),
        event({ id: 3, role: "tool", tool_call_id: "c", tool_output_text: "ok" }),
      ];
      render({ projection: { items: [asked("a"), ...saved] } });
      expect(root().children).toHaveLength(2);
      expect(stack()).toBe("1 action Run the tests");
    });

    it("draws no row for the result of a call it never saw start", () => {
      const result = (id: string) =>
        ({ ...ev({ id: "synthetic:preview:10:result" as unknown as number, role: "tool", tool_name: "Bash", tool_call_id: id, tool_call_state: "completed", tool_output_text: "ok", event_origin: "live_provisional", timestamp: "2026-11-15T10:00:31Z" }), session_id: "a" }) as AgentSessionProjectionItem;
      render({ projection: { items: [asked("a"), result("x")] } });
      expect(root().children).toHaveLength(1);
    });
  });

  describe("reading memory and return context", () => {
    const call = (id: number, session: string) =>
      ({ ...ev({ id, role: "assistant", content_text: null, tool_name: "Bash", tool_call_id: `t${id}`, tool_call_state: "completed", tool_input_json: { command: "echo hi" }, ...servedShellText({ command: "echo hi" }) }), session_id: session }) as AgentSessionProjectionItem;
    const result = (id: number, callId: string, session: string) =>
      ({ ...ev({ id, role: "tool", tool_call_id: callId, tool_output_text: "hi", tool_call_state: "completed" }), session_id: session }) as AgentSessionProjectionItem;
    const renderWith = (items: AgentSessionProjectionItem[], stick: boolean, returnContext?: Record<string, unknown> | null) => {
      sequence += 1;
      const bytes = new TextEncoder().encode(JSON.stringify({ projection: { items } }));
      const base64 = btoa(Array.from(bytes, (byte) => String.fromCharCode(byte)).join(""));
      return renderTranscript(base64, stick, sequence, "snapshot", null, returnContext as never);
    };

    it("tracks saved row timestamps excluding live previews and resets cleanly across pooled sessions", () => {
      const asked = { ...ev({ id: 1, role: "user", content_text: "run it" }), session_id: "s-a" } as AgentSessionProjectionItem;
      const live = {
        ...ev({ id: "synthetic:preview:9" as unknown as number, role: "assistant", content_text: "streaming", event_origin: "live_provisional", timestamp: "2026-11-15T10:00:55Z" }),
        session_id: "s-a",
      } as AgentSessionProjectionItem;
      const m1 = renderWith([asked, live], true, { sessionKey: "s-a", reset: true, memory: null, initialUnread: false, isRunning: false });
      expect(m1.reading_memory).toEqual({
        atBottom: true,
        seenThrough: Date.parse("2026-11-15T10:00:01Z"),
        rowId: null,
        rowOffset: 0,
      });

      // Returning to s-a with catch-up rows keeps reading_memory null until the
      // rows arrive (so a cached snapshot never overwrites the saved cursor).
      const mWait = renderWith([asked], true, {
        sessionKey: "s-a",
        reset: true,
        memory: m1.reading_memory,
        initialUnread: false,
        isRunning: false,
      });
      expect(mWait.reading_memory).toBeNull();

      // Switching a pooled WebView to s-b resets the previous return state.
      const other = { ...ev({ id: 10, role: "user", content_text: "other session" }), session_id: "s-b" } as AgentSessionProjectionItem;
      const mB = renderWith([other, call(11, "s-b"), result(12, "t11", "s-b")], true, {
        sessionKey: "s-b",
        reset: true,
        memory: null,
        initialUnread: false,
        isRunning: false,
      });
      expect(mB.reading_memory?.seenThrough).toBe(Date.parse("2026-11-15T10:00:12Z"));
    });

    it("advances seenThrough when scrolled back to bottom after reading and accepts late unread facts", () => {
      const asked = { ...ev({ id: 1, role: "user", content_text: "first" }), session_id: "s-c" } as AgentSessionProjectionItem;
      const reply = { ...ev({ id: 2, role: "assistant", content_text: "done" }), session_id: "s-c" } as AgentSessionProjectionItem;
      renderWith([asked, reply], true, { sessionKey: "s-c", reset: true, memory: null, initialUnread: false, isRunning: false });
      setStickToBottom(false);
      // Simulate scrolling back down to the tail without a new renderTranscript call.
      setStickToBottom(true);
      expect(readingMemory()?.seenThrough).toBe(Date.parse("2026-11-15T10:00:02Z"));

      // Late server facts arriving after dated rows still apply (no seenThrough === null trap).
      const late = applyReturnContext({ sessionKey: "s-c", initialUnread: true, activityState: "quiescent", activeCallCount: 0 });
      expect(late.stick_to_bottom).toBe(true); // jsdom has zero height so short turn clamps to bottom
    });

    it("re-pins to the bottom if a missing mid-read restore expires", () => {
      vi.useFakeTimers();
      try {
        const asked = { ...ev({ id: 1, role: "user", content_text: "hello" }), session_id: "s-d" } as AgentSessionProjectionItem;
        const m = renderWith([asked], true, {
          sessionKey: "s-d",
          reset: true,
          memory: { atBottom: false, seenThrough: Date.parse("2026-11-15T10:00:01Z"), rowId: "prose:missing", rowOffset: 0 },
          initialUnread: false,
          isRunning: false,
        });
        expect(m.stick_to_bottom).toBe(false);
        expect(m.reading_memory).toBeNull();
        vi.advanceTimersByTime(8_500);
        expect(readingMemory()).toEqual({
          atBottom: true,
          seenThrough: Date.parse("2026-11-15T10:00:01Z"),
          rowId: null,
          rowOffset: 0,
        });
      } finally {
        vi.useRealTimers();
      }
    });
  });
});
