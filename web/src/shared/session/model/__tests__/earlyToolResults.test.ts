// OMP over a Cursor model writes a tool call only when the whole reply ends, so
// a background job that finished meanwhile has its output in the file first. A
// turn on 2026-12-31 read "40 actions" for 39 calls, and the finished command
// showed "moved to the background" instead of its output.
import { describe, expect, it } from "vitest";
import type { AgentEvent, AgentSessionProjectionItem } from "@/shared/api/agents";
import type { ToolInteraction } from "../types";
import { buildTimelineModel } from "../timelineModel";

const MOVED = "Command moved to the background as job audit.";
const OUTPUT = "Audit finished: 3 findings.";

function row(id: string, at: string, partial: Partial<AgentEvent>, sessionId = "s1"): AgentSessionProjectionItem {
  const event = {
    id,
    content_text: null,
    tool_name: "bash",
    tool_input_json: null,
    tool_output_text: null,
    tool_call_id: "c1",
    timestamp: `2026-12-31T20:${at}Z`,
    in_active_context: true,
    ...partial,
  } as unknown as AgentEvent;
  return { kind: "event", session_id: sessionId, event, timestamp: event.timestamp } as unknown as AgentSessionProjectionItem;
}

const start = row("start", "30:24", { role: "assistant", item: { kind: "tool_start" } as never });
const finished = row("finished", "32:33", { role: "tool", tool_output_text: OUTPUT });
const call = row("call", "32:49", { role: "assistant", tool_input_json: { command: "audit" } });
const moved = row("moved", "32:49", { role: "tool", tool_output_text: MOVED });

function tools(items: AgentSessionProjectionItem[]): ToolInteraction[] {
  return buildTimelineModel(items).items.flatMap((item) => (item.kind === "tool" ? [item.interaction] : []));
}

describe("a result that stands before its call", () => {
  it("settles the call with the job's output, as one row", () => {
    const [only, ...rest] = tools([finished, call, moved]);
    expect(rest).toEqual([]);
    expect(only.pairing).toBe("id");
    expect(only.callEvent?.id).toBe("call");
    expect(only.resultEvent?.tool_output_text).toBe(OUTPUT);
  });

  it("opens that row from every record of the call", () => {
    const { selectionMap, eventIdToSelectionKey } = buildTimelineModel([finished, call, moved]);
    const keys = ["finished", "call", "moved"].map((id) => eventIdToSelectionKey.get(id as never));
    expect(new Set(keys).size).toBe(1);
    expect(selectionMap.get(keys[0]!)?.kind).toBe("tool");
  });

  it("pairs with the announced start while the reply is still open", () => {
    const [only, ...rest] = tools([start, finished]);
    expect(rest).toEqual([]);
    expect(only.callEvent?.id).toBe("start");
    expect(only.resultEvent?.tool_output_text).toBe(OUTPUT);
  });

  it("still lets a job that finishes after its call replace the first result", () => {
    const [only, ...rest] = tools([call, moved, finished]);
    expect(rest).toEqual([]);
    expect(only.resultEvent?.tool_output_text).toBe(OUTPUT);
  });

  it("stays its own row when the call belongs to another session", () => {
    const elsewhere = row("call", "32:49", { role: "assistant" }, "s2");
    expect(tools([finished, elsewhere]).map((tool) => tool.pairing)).toEqual(["orphan", "id"]);
  });
});
