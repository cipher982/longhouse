import { describe, expect, it } from "vitest";
import type { AgentSessionProjectionResponse } from "../agents";
import { denseOlderLimit } from "../useAgentSessions";

const page = (rows: Array<{ role: string; tool_name?: string | null }>) =>
  ({ items: rows.map((event, id) => ({ kind: "event", event: { id, ...event } })) }) as unknown as AgentSessionProjectionResponse;

describe("denseOlderLimit", () => {
  it("reads five times as many rows above a page that is mostly tool calls, up to the server's 1,000", () => {
    const tools = page([
      { role: "user" },
      ...Array.from({ length: 9 }, (_, i) => ({ role: i % 2 ? "tool" : "assistant", tool_name: "Bash" })),
    ]);
    expect(denseOlderLimit(tools, 200)).toBe(1000);
    expect(denseOlderLimit(tools, 100)).toBe(500);
  });

  it("keeps the query's limit above prose pages and empty pages", () => {
    expect(denseOlderLimit(page([{ role: "user" }, { role: "assistant" }, { role: "assistant", tool_name: "Read" }]), 200)).toBeUndefined();
    expect(denseOlderLimit(page([]), 200)).toBeUndefined();
  });
});
