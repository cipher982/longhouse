import { describe, expect, it } from "vitest";
import type { TimelineItem, ToolInteraction } from "@/shared/session/model";
import {
  countToolCallsThisTurn,
  getRunningTurnStartMs,
  servedRunningCall,
  servedRunningCallCount,
} from "../toolActivity";

function toolInteraction(overrides: Partial<ToolInteraction> = {}): ToolInteraction {
  return {
    key: "tool-1",
    toolName: "Bash",
    callEvent: null,
    resultEvent: {
      id: 2,
      role: "tool",
      content_text: null,
      tool_name: "Bash",
      tool_input_json: null,
      tool_output_text: "ok",
      tool_call_id: "c1",
      timestamp: "2026-04-15T16:00:00Z",
      in_active_context: true,
    },
    pairing: "id",
    anchorId: 1,
    timestamp: "2026-04-15T16:00:00Z",
    presentation: null,
    // Spread last so an explicit `null` override (e.g. resultEvent: null for
    // a still-running interaction) isn't swallowed by a `??` default.
    ...overrides,
  };
}

function userMessage(id: number): TimelineItem {
  return {
    kind: "message",
    event: {
      id,
      role: "user",
      content_text: "go",
      tool_name: null,
      tool_input_json: null,
      tool_output_text: null,
      tool_call_id: null,
      timestamp: "2026-04-15T15:59:00Z",
      in_active_context: true,
    },
  };
}

function toolItem(interaction: ToolInteraction): TimelineItem {
  return { kind: "tool", interaction };
}

describe("countToolCallsThisTurn", () => {
  it("counts tool calls only since the last user message", () => {
    const items: TimelineItem[] = [
      toolItem(toolInteraction({ key: "before-1" })),
      userMessage(1),
      toolItem(toolInteraction({ key: "after-1" })),
      toolItem(toolInteraction({ key: "after-2" })),
    ];
    expect(countToolCallsThisTurn(items)).toBe(2);
  });

  it("counts every loaded tool call when no user message has loaded yet", () => {
    const items: TimelineItem[] = [
      toolItem(toolInteraction({ key: "a" })),
      toolItem(toolInteraction({ key: "b" })),
    ];
    expect(countToolCallsThisTurn(items)).toBe(2);
  });
});

describe("getRunningTurnStartMs", () => {
  it("reads the server's turn start before anything in the loaded thread", () => {
    const items: TimelineItem[] = [userMessage(1)];
    const state = { turn: { started_at: "2026-04-15T15:30:00Z" } } as never;
    expect(getRunningTurnStartMs(state, items)).toBe(Date.parse("2026-04-15T15:30:00Z"));
  });

  it("falls back to the most recent loaded user message when the server has no turn", () => {
    const items: TimelineItem[] = [
      userMessage(1),
      toolItem(toolInteraction({ key: "a" })),
      {
        kind: "message",
        event: {
          id: 2,
          role: "user",
          content_text: "go again",
          tool_name: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          timestamp: "2026-04-15T16:05:00Z",
          in_active_context: true,
        },
      },
      toolItem(toolInteraction({ key: "b" })),
    ];
    expect(getRunningTurnStartMs({ turn: { started_at: null } } as never, items)).toBe(Date.parse("2026-04-15T16:05:00Z"));
  });

  it("returns null when no user message has loaded", () => {
    const items: TimelineItem[] = [toolItem(toolInteraction({ key: "a" }))];
    expect(getRunningTurnStartMs(null, items)).toBeNull();
  });
});

describe("servedRunningCall", () => {
  it("returns null when the server names no running call", () => {
    expect(servedRunningCall({ turn: { active_call_count: 0, lead_call: null } } as never)).toBeNull();
    expect(servedRunningCallCount({ turn: { active_call_count: null } } as never)).toBe(0);
  });

  it("labels the lead call by its headline, else its status phrase", () => {
    const lead = { tool_call_id: "c1", tool: "exec_command", status: "Running a command", headline: null };
    expect(servedRunningCall({ turn: { active_call_count: 2, lead_call: lead } } as never)).toEqual({
      toolName: "exec_command",
      label: "Running a command",
      hasHeadline: false,
    });
    expect(
      servedRunningCall({ turn: { active_call_count: 1, lead_call: { ...lead, headline: "Run the unit tests" } } } as never),
    ).toEqual({ toolName: "exec_command", label: "Run the unit tests", hasHeadline: true });
    expect(servedRunningCallCount({ turn: { active_call_count: 2 } } as never)).toBe(2);
  });
});

describe("getRunningTurnStartMs with a recorded send", () => {
  it("counts a recorded Longhouse send newer than the transcript's turn start", () => {
    const state = { turn: { started_at: "2026-04-15T15:30:00Z" }, last_user_input_at: "2026-04-15T15:40:00Z" } as never;
    expect(getRunningTurnStartMs(state, [])).toBe(Date.parse("2026-04-15T15:40:00Z"));
  });
});
