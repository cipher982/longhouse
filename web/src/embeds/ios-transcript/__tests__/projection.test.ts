import { beforeEach, describe, expect, it, vi } from "vitest";
import type { AgentEvent, AgentSessionProjectionItem } from "@/shared/api/agents";
import { renderTranscript, resetTranscriptStateForTesting } from "../render";
import type { OverlayRow, TranscriptPayload } from "../types";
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
      render({
        projection: {
          items: [asked, live, steer],
          overlay: [
            { ...sent("input-steer", "steer now", "steer"), phase: "working" },
            { ...sent("input-new", "new send"), phase: "working" },
          ],
        },
      });
      const texts = Array.from(root().children).map((n) => n.textContent ?? "");
      const at = (needle: string) => texts.findIndex((t) => t.includes(needle));
      expect(at("Streaming reply")).toBeGreaterThan(-1);
      expect(at("new send")).toBeLessThan(at("Streaming reply"));
      expect(at("steer now")).toBeGreaterThan(at("Streaming reply"));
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

    it("draws no row for a live call", () => {
      render({ projection: { items: [asked("a"), { ...ev({ id: "synthetic:preview:9:call" as unknown as number, role: "assistant", tool_name: "Bash", tool_call_id: "c", tool_call_state: "running", event_origin: "live_provisional" }), session_id: "a" } as AgentSessionProjectionItem] } });
      expect(root().children).toHaveLength(1);
    });
  });
});
