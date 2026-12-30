import { describe, expect, it } from "vitest";
import type { AgentEvent, AgentSessionProjectionItem } from "@/shared/api/agents";
import { agentTailOf } from "../agentTail";

let id = 0;
const row = (over: Partial<AgentEvent>) => {
  id += 1;
  const timestamp = new Date(Date.UTC(2026, 3, 15, 16, 0, id)).toISOString();
  const event = { id, role: "assistant", content_text: null, tool_name: null, tool_input_json: null, tool_output_text: null, tool_call_id: null, timestamp, in_active_context: true, ...over };
  return { hash: String(id), item: { kind: "event", session_id: "worker", timestamp, event } as unknown as AgentSessionProjectionItem };
};
const thought = (text: string) => row({ role: "system", interaction_kind: "provider_reasoning", content_text: text, item: { kind: "reasoning", visibility: "full" } } as Partial<AgentEvent>);
const call = (name: string, input: Record<string, unknown>, state: string, over: Partial<AgentEvent> = {}) =>
  row({ tool_name: name, tool_input_json: input, tool_call_id: `call-${id}`, tool_call_state: state, ...over } as Partial<AgentEvent>);
const result = (of: ReturnType<typeof call>, text = "ok") =>
  row({ role: "tool", tool_name: of.item.event!.tool_name, tool_call_id: of.item.event!.tool_call_id, tool_output_text: text });

describe("an agent's tail", () => {
  it("is its newest thought and calls, those still running last", () => {
    const slow = call("Bash", { command: "make check" }, "running", { tool_intent: "Run the checks", tool_intent_source: "authored" } as Partial<AgentEvent>);
    const quick = call("Read", { file_path: "/repo/a.ts" }, "completed");
    const tail = agentTailOf([thought("First idea."), slow, thought("Second idea."), quick, result(quick)]);
    expect(tail.said).toMatchObject({ kind: "thought", text: "Second idea." });
    expect(tail.calls).toHaveLength(2);
    expect(tail.calls[1]).toMatchObject({ tone: "running" });
    // What a command is for, not the command.
    expect(tail.calls[1].line).toMatchObject({ text: "Run the checks", command: null });
  });

  it("shows what it wrote where the provider keeps its thoughts", () => {
    expect(agentTailOf([row({ content_text: "Reading the parser first." })]).said?.text).toBe("Reading the parser first.");
  });

  it("answers with its last message, or with what an Antigravity agent sent its parent", () => {
    expect(agentTailOf([row({ content_text: "Working on it." }), row({ content_text: "Two callers build their own query." })]).report?.text).toBe("Two callers build their own query.");
    const send = call("send_message", { Recipient: "parent", Message: "The draft has 14 entries." }, "completed");
    expect(agentTailOf([send, result(send), row({ content_text: "I have sent the report." })]).report?.text).toBe("The draft has 14 entries.");
  });

  it("does not take an answer to an earlier task for the answer to this one", () => {
    const send = call("send_message", { Message: "Old answer." }, "completed");
    const tail = agentTailOf([send, result(send), row({ role: "user", content_text: "One more thing." }), row({ content_text: "Done with that too." })]);
    expect(tail.report?.text).toBe("Done with that too.");
  });

  it("is empty for a transcript that has not begun", () => {
    expect(agentTailOf([])).toEqual({ said: null, calls: [], report: null });
  });
});
