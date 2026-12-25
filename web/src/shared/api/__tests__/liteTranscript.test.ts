import { describe, expect, it } from "vitest";
import { hydrateTranscriptAnswer } from "../liteTranscript";
import type { AgentSessionProjectionItem } from "../agents";
import type { TranscriptAnswer } from "@/shared/transcript/window";

const sent = [
    { kind: "event", timestamp: "2026-10-06T12:00:00Z", event: { id: "e1", cursor: "c1", role: "user", content_text: "run the tests" } },
    {
      kind: "event",
      timestamp: "2026-10-06T12:00:01Z",
      event: {
        id: "e2",
        cursor: "c2",
        role: "assistant",
        tool_name: "Bash",
        tool_call_id: "t1",
        tool_input_json: { command: "pytest -q" },
        tool_presentation_ref: "p1",
        tool_presentation_input: "same",
        tool_presentation_shell_summary: { aggregate: null },
      },
    },
    {
      kind: "event",
      timestamp: "2026-10-06T12:00:02Z",
      event: {
        id: "e3",
        cursor: "c3",
        role: "tool",
        tool_call_id: "t1",
        tool_output_text: "line 1\nline 2\n… 30 more lines …",
        tool_output_truncated: true,
        tool_output_original_chars: 9000,
        in_active_context: false,
      },
    },
];

/** What the page gets for an answer that sent `items`. */
const hydrated = (items: unknown[] = sent) => {
  const answer = hydrateTranscriptAnswer({
    session_id: "s-1", start: "c1", has_older: true, total: 3, abandoned_events: 0, transcript_revision: 4,
    tool_presentations: { p1: { version: 2, tool_name: "bash", label: "Bash", wrapper_recedes: false } },
    rows: items.map((item, at) => ({ hash: String(at).padStart(8, "0"), item })),
  } as unknown as TranscriptAnswer);
  return { answer, items: answer.rows.map((row) => (row as { item: AgentSessionProjectionItem }).item) };
};

describe("hydrateTranscriptAnswer", () => {
  it("rebuilds the full event shape", () => {
    const { answer, items: [user, call, result] } = hydrated();

    expect(answer).not.toHaveProperty("tool_presentations");
    expect(answer).toMatchObject({ start: "c1", has_older: true, transcript_revision: 4 });
    expect(user.session_id).toBe("s-1");
    expect(user.action).toBeNull();
    expect(user.event).toMatchObject({
      id: "e1",
      content_text: "run the tests",
      tool_name: null,
      tool_output_text: null,
      tool_input_json: null,
      tool_presentation: null,
      timestamp: "2026-10-06T12:00:00Z",
      in_active_context: true,
      is_head_branch: true,
      media_refs: [],
    });
    expect(user.event).not.toHaveProperty("lite_body");
    expect(call.event?.tool_presentation).toMatchObject({
      label: "Bash",
      tool_input_json: { command: "pytest -q" },
      shell_summary: { aggregate: null },
      children: [],
    });
    expect(result.event?.in_active_context).toBe(false);
    expect(result.event?.lite_body).toEqual({ session_id: "s-1", cursor: "c3" });
  });

  it("keeps item facts, which the timeline uses to hide a text-less reasoning row", () => {
    const withheld = { kind: "reasoning", visibility: "withheld" } as const;
    const events = hydrated([
      ...sent,
      {
        kind: "event",
        timestamp: "2026-10-06T12:00:03Z",
        event: { id: "e4", cursor: "c4", role: "system", interaction_kind: "provider_reasoning", item: withheld },
      },
    ]).items.map((item) => item.event);

    expect(events[3]?.item).toEqual(withheld);
    expect(events[0]?.item).toBeNull();
  });

  it("passes on the rows it is told to keep", () => {
    const answer = { session_id: "s-1", rows: [{ keep: [2, 5] }] } as unknown as TranscriptAnswer;
    expect(hydrateTranscriptAnswer(answer).rows).toEqual([{ keep: [2, 5] }]);
  });
});
