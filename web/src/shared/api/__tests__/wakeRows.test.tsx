import { QueryClient } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";
import { applyWakeRows, heldTranscriptRevision, type WakeRows } from "../useAgentSessions";
import type { AgentSessionProjectionItem, AgentSessionProjectionResponse } from "../index";

const apiMocks = vi.hoisted(() => ({
  fetchAgentSessions: vi.fn(),
  fetchAgentSessionProjection: vi.fn(),
  fetchAgentSessionWorkspace: vi.fn(),
  fetchAgentFilters: vi.fn(),
  fetchRecall: vi.fn(),
  fetchRecallContext: vi.fn(),
}));

vi.mock("../index", () => apiMocks);

type EventFields = Partial<NonNullable<AgentSessionProjectionItem["event"]>>;

function row(id: number, fields: EventFields = {}): AgentSessionProjectionItem {
  const timestamp = `2026-10-06T12:00:${String(id % 60).padStart(2, "0")}Z`;
  return {
    kind: "event",
    session_id: "s",
    timestamp,
    event: {
      id,
      cursor: `c-${id}`,
      role: "assistant",
      content_text: `event ${id}`,
      tool_input_json: null,
      tool_output_text: null,
      tool_call_id: null,
      tool_call_state: null,
      timestamp,
      ...fields,
    } as NonNullable<AgentSessionProjectionItem["event"]>,
  };
}

function tail(items: AgentSessionProjectionItem[], revision = 10): AgentSessionProjectionResponse {
  return {
    root_session_id: "s",
    focus_session_id: "s",
    head_session_id: "s",
    path_session_ids: ["s"],
    items,
    total: items.length,
    generation_id: "gen-1",
    has_more: false,
    next_cursor: null,
    transcript_revision: revision,
  };
}

function wake(items: AgentSessionProjectionItem[], base = 10, next = 11, toolStates: Record<string, string> = {}): WakeRows {
  return { ...tail(items, next), base_revision: base, transcript_revision: next, tool_states: toolStates, events_added: items.length };
}

let counter = 0;
function seeded(held: AgentSessionProjectionResponse, branchMode: "head" | "all" = "head") {
  counter += 1;
  const sessionId = `wake-${counter}`;
  const queryClient = new QueryClient();
  const key = ["agent-session-projection-infinite", sessionId, { limit: 200, branch_mode: branchMode }];
  queryClient.setQueryData(key, { pages: [held], pageParams: [{ anchor: "tail" }] });
  const tailOf = () => queryClient.getQueryData<{ pages: AgentSessionProjectionResponse[] }>(key)?.pages.at(-1);
  return { queryClient, sessionId, tailOf };
}

describe("applyWakeRows", () => {
  it("appends the rows when the page holds the revision they follow, and moves it to theirs", () => {
    const { queryClient, sessionId, tailOf } = seeded(tail([row(1), row(2)]));
    const outcome = applyWakeRows(queryClient, sessionId, wake([row(3), row(4)]));
    expect(outcome.applied).toBe(true);
    expect(tailOf()?.items.map((item) => item.event?.id)).toEqual([1, 2, 3, 4]);
    expect(tailOf()?.total).toBe(4);
    expect(heldTranscriptRevision(queryClient, sessionId)).toBe(11);
    expect(apiMocks.fetchAgentSessionProjection).not.toHaveBeenCalled();
  });

  it("finishes a held call the commit's result row names", () => {
    const call = row(2, { tool_name: "exec", tool_call_id: "call-1", tool_call_state: "running" });
    const { queryClient, sessionId, tailOf } = seeded(tail([row(1), call]));
    const result = row(3, { role: "tool", tool_name: "exec", tool_call_id: "call-1", tool_call_state: "failed" });
    expect(applyWakeRows(queryClient, sessionId, wake([result], 10, 11, { "call-1": "failed" })).applied).toBe(true);
    expect(tailOf()?.items.map((item) => item.event?.tool_call_state)).toEqual([null, "failed", "failed"]);
  });

  it("finishes a call held above the tail from the states the wake names, without a read", () => {
    // Review of de1f5b4ea, finding 9: only the tail took the new states, so a
    // call held on an older page waited on a read to stop spinning.
    counter += 1;
    const sessionId = `wake-${counter}`;
    const queryClient = new QueryClient();
    const key = ["agent-session-projection-infinite", sessionId, { limit: 200, branch_mode: "head" }];
    const call = row(1, { tool_name: "exec", tool_call_id: "call-1", tool_call_state: "running" });
    queryClient.setQueryData(key, {
      pages: [{ ...tail([call]), has_more: true, next_cursor: "c-0" }, tail([row(2), row(3)])],
      pageParams: [{ anchor: "tail", retained: true }, { anchor: "tail" }],
    });
    apiMocks.fetchAgentSessionProjection.mockClear();
    const result = row(4, { role: "tool", tool_name: "exec", tool_call_id: "call-1", tool_call_state: "completed" });
    expect(applyWakeRows(queryClient, sessionId, wake([result], 10, 11, { "call-1": "completed" })).applied).toBe(true);
    const pages = queryClient.getQueryData<{ pages: AgentSessionProjectionResponse[] }>(key)!.pages;
    expect(pages[0].items[0].event?.tool_call_state).toBe("completed");
    expect(apiMocks.fetchAgentSessionProjection).not.toHaveBeenCalled();
  });

  it("holds rows that follow a revision not held yet, and refuses rows that skip one", () => {
    const { queryClient, sessionId, tailOf } = seeded(tail([row(1)], 10));
    expect(applyWakeRows(queryClient, sessionId, wake([row(3)], 11, 12))).toEqual({ applied: false, reason: "behind" });
    // The page is past the revision these rows follow but not at theirs: a read decides.
    const ahead = seeded(tail([row(1)], 12));
    expect(applyWakeRows(ahead.queryClient, ahead.sessionId, wake([row(3)], 11, 13))).toEqual({ applied: false, reason: "revision" });
    expect(tailOf()?.items).toHaveLength(1);
  });

  it("applies nothing for rows the page already covers", () => {
    const { queryClient, sessionId, tailOf } = seeded(tail([row(1), row(2)], 12));
    expect(applyWakeRows(queryClient, sessionId, wake([row(2)], 10, 11)).applied).toBe(true);
    expect(tailOf()?.items.map((item) => item.event?.id)).toEqual([1, 2]);
  });

  it("reads instead when a held row could read differently after these rows", () => {
    const cases: Array<[string, AgentSessionProjectionItem[], AgentSessionProjectionItem[]]> = [
      ["tool_start", [row(1, { item: { kind: "tool_start" } } as EventFields)], [row(2)]],
      ["notice_tail", [row(1), row(2, { cursor: null })], [row(3)]],
      ["turn_end", [row(1, { turn_end: { duration_ms: 1, ended_at: "2026-10-06T12:00:05Z" } } as EventFields)], [row(3)]],
      ["already_held", [row(1), row(2)], [row(2)]],
    ];
    for (const [reason, held, pushed] of cases) {
      const { queryClient, sessionId, tailOf } = seeded(tail(held));
      expect(applyWakeRows(queryClient, sessionId, wake(pushed))).toEqual({ applied: false, reason });
      expect(tailOf()?.items).toEqual(held);
    }
  });

  it("applies rows from a rebuilt generation that follow the held revision: row ids are permanent", () => {
    const other = seeded(tail([row(1)]));
    expect(applyWakeRows(other.queryClient, other.sessionId, { ...wake([row(2)]), generation_id: "gen-2" })).toMatchObject({
      applied: true,
    });
  });

  it("reads instead for a stitched thread or an all-branches view", () => {
    const stitched = seeded({ ...tail([row(1)]), path_session_ids: ["p", "s"] });
    expect(applyWakeRows(stitched.queryClient, stitched.sessionId, wake([row(2)]))).toEqual({ applied: false, reason: "stitched" });
    const all = seeded(tail([row(1)]), "all");
    expect(applyWakeRows(all.queryClient, all.sessionId, wake([row(2)]))).toEqual({ applied: false, reason: "all_branches" });
  });
});
