import { describe, expect, it } from "vitest";
import type { AgentEvent, AgentSessionProjectionItem } from "@/shared/api/agents";
import { describeCompaction } from "../compaction";
import { presentTranscript } from "../presentTranscript";
import { buildTimelineModel } from "../timelineModel";

const SUMMARY =
  "This session is being continued from a previous conversation that ran out of context.\n\n" +
  "Summary:\n1. Primary request: fix the cabin ethernet bridge.";

function event(id: number, fields: Partial<AgentEvent>): AgentSessionProjectionItem {
  return {
    kind: "event",
    session_id: "s-1",
    timestamp: `2026-12-10T16:19:5${id}Z`,
    event: {
      id,
      role: "system",
      content_text: null,
      timestamp: `2026-12-10T16:19:5${id}Z`,
      ...fields,
    } as AgentEvent,
  };
}

const RESUME = "# Resuming from a compaction\n\nYou are continuing work on the task described above.";

describe("describeCompaction", () => {
  it("reads the served object: trigger, tokens before and after, duration", () => {
    const described = describeCompaction({
      content_text: "Conversation compacted",
      compaction: { key: "m1", part: "marker", trigger: "auto", pre_tokens: 516_045, post_tokens: 6_243, duration_ms: 41_000 },
    });
    expect(described).toEqual({
      title: "Context compacted",
      detail: "Auto · 516k → 6.2k tokens · 41s",
      derivedNote: null,
      micro: false,
      summary: null,
    });
  });

  it("serves the row's text as the summary only when the server says it is one", () => {
    const whole = { key: "c1", part: "whole" as const, pre_tokens: 516_045, summary_tokens: 900, summary: "text" as const, derived: ["pre_tokens"] };
    expect(describeCompaction({ content_text: RESUME, compaction: whole })).toEqual({
      title: "Context compacted",
      detail: "516k tokens · 900-token summary",
      derivedNote: "Computed from several provider counts: tokens before",
      micro: false,
      summary: RESUME,
    });
    // A marker's text is a label, however long.
    expect(describeCompaction({ content_text: SUMMARY, compaction: { key: "m", part: "marker" } }).summary).toBeNull();
  });

  it("says so when the provider stored the summary encrypted", () => {
    const described = describeCompaction({
      content_text: "Conversation compacted",
      compaction: { key: "resp_1", part: "whole", pre_tokens: 240_000, summary: "encrypted" },
    });
    expect(described.detail).toBe("240k tokens · summary encrypted by the provider");
    expect(described.summary).toBeNull();
  });

  it("reads a microcompact", () => {
    expect(
      describeCompaction({ content_text: "Context microcompacted", compaction: { key: "u", part: "marker", kind: "micro", tokens_saved: 42_000 } }),
    ).toMatchObject({ title: "Context microcompacted", detail: "42k saved", micro: true });
  });

  it("shows the size after when the provider recorded only that", () => {
    const described = describeCompaction({
      content_text: "Conversation compacted",
      compaction: { key: "m1", part: "marker", post_tokens: 6_243 },
    });
    expect(described.detail).toBe("6.2k tokens after");
  });

  it("draws a row with no served object as a bare divider", () => {
    expect(describeCompaction({ content_text: "Conversation compacted [trigger=auto pre_tokens=155708]" })).toEqual({
      title: "Context compacted",
      detail: null,
      derivedNote: null,
      micro: false,
      summary: null,
    });
  });
});

describe("compaction rows in the timeline", () => {
  const marker = (id: number, extra: Record<string, unknown> = {}) =>
    event(id, {
      interaction_kind: "compaction_boundary",
      content_text: "Conversation compacted",
      compaction: { key: "m1", part: "marker", trigger: "manual", pre_tokens: 167_000, ...extra },
    });
  const summary = (id: number, key = "m1") =>
    event(id, { role: "user", interaction_kind: "compaction_boundary", content_text: SUMMARY, compaction: { key, part: "summary", summary: "text" } });

  it("folds records that share a key into one item", () => {
    const model = buildTimelineModel([marker(1), event(2, { role: "assistant", content_text: "ok" }), summary(3)]);
    const compactions = model.items.filter((item) => item.kind === "compaction");
    expect(compactions).toHaveLength(1);
    const [item] = compactions;
    expect(item.kind === "compaction" && item.event.id).toBe(1);
    expect(item.kind === "compaction" && item.parts?.map((part) => part.id)).toEqual([3]);
    expect(model.eventIdToSelectionKey.get(3)).toBe("compaction:1");
  });

  it("joins a summary keyed by an ancestor the marker covers", () => {
    const model = buildTimelineModel([marker(1, { covers: ["att-1", "att-2"] }), summary(2, "att-2")]);
    expect(model.items.filter((item) => item.kind === "compaction")).toHaveLength(1);
  });

  it("keeps the numbers when they sit on the summary row (OpenCode)", () => {
    const items = [
      event(1, { interaction_kind: "compaction_boundary", content_text: "Conversation compacted", compaction: { key: "msg_c1", part: "marker", trigger: "auto" } }),
      event(2, {
        interaction_kind: "compaction_boundary",
        content_text: SUMMARY,
        compaction: { key: "msg_c1", part: "summary", summary: "text", pre_tokens: 151_200, summary_tokens: 900, derived: ["pre_tokens"] },
      }),
    ];
    const rows = presentTranscript({ items }).filter((row) => row.kind === "compaction");
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ subtitle: "Auto · 151.2k tokens · 900-token summary", body: SUMMARY });
  });

  it("keeps every summary record of one compaction", () => {
    const second = event(4, { role: "user", interaction_kind: "compaction_boundary", content_text: "Second block.", compaction: { key: "m1", part: "summary", summary: "text" } });
    const rows = presentTranscript({ items: [marker(1), summary(3), second] }).filter((row) => row.kind === "compaction");
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ body: `${SUMMARY}\n\nSecond block.` });
  });

  it("opens the one row for every record of the compaction", () => {
    const model = buildTimelineModel([marker(1), event(2, { role: "assistant", content_text: "ok" }), summary(3)]);
    expect(model.eventIdToRowId.get(1)).toBe("event-1");
    expect(model.eventIdToRowId.get(3)).toBe("event-1");
  });

  it("keeps compactions of two sessions of a continuation thread apart under one key", () => {
    // A key a provider mints from its own position (`line:<offset>`,
    // Antigravity's step) is unique only within its session.
    const inSession = (item: AgentSessionProjectionItem, sessionId: string): AgentSessionProjectionItem => ({ ...item, session_id: sessionId });
    const seam = { kind: "seam", session_id: "s-2", timestamp: "2026-12-10T16:19:55Z" } as AgentSessionProjectionItem;
    const model = buildTimelineModel([
      inSession(marker(1, { key: "line:42" }), "s-1"),
      seam,
      inSession(marker(6, { key: "line:42" }), "s-2"),
    ]);
    expect(model.items.filter((item) => item.kind === "compaction")).toHaveLength(2);
    expect(model.eventIdToRowId.get(6)).toBe("event-6");
  });

  it("keeps compactions with different keys apart, adjacent or not", () => {
    const model = buildTimelineModel([marker(1), summary(2, "m2")]);
    expect(model.items.filter((item) => item.kind === "compaction")).toHaveLength(2);
  });

  it("hands iOS the same title, detail and summary", () => {
    const items = [marker(1, { trigger: "auto", post_tokens: 9_000 }), summary(2)];
    const rows = presentTranscript({ items }).filter((row) => row.kind === "compaction");
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ title: "Context compacted", subtitle: "Auto · 167k → 9k tokens", body: SUMMARY });
  });
});
