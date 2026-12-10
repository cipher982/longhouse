import { describe, expect, it } from "vitest";
import type { AgentEvent, AgentSessionProjectionItem } from "@/shared/api/agents";
import { describeCompaction, isCompactionSummaryText } from "../compaction";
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

describe("describeCompaction", () => {
  it("reads the served fact: trigger, tokens before and after, duration", () => {
    const described = describeCompaction({
      content_text: "Conversation compacted",
      compaction: { trigger: "auto", pre_tokens: 516_045, post_tokens: 6_243, duration_ms: 41_000, micro: false },
    });
    expect(described).toEqual({
      title: "Context compacted",
      detail: "Auto · 516k → 6.2k tokens · 41s",
      micro: false,
      summary: null,
    });
  });

  it("keeps reading the numbers older rows carry in their label", () => {
    expect(describeCompaction({ content_text: "Conversation compacted [trigger=auto pre_tokens=155708]" })).toMatchObject({
      title: "Context compacted",
      detail: "Auto · 155.7k tokens",
      micro: false,
    });
    expect(
      describeCompaction({ content_text: "Microcompacted tool outputs [trigger=auto pre_tokens=180000 tokens_saved=42000]" }),
    ).toMatchObject({ title: "Context microcompacted", detail: "Auto · 180k tokens · 42k saved", micro: true });
  });

  it("serves a provider's own summary as the summary, not as the detail line", () => {
    const resume = "# Resuming from a compaction\n\nYou are continuing work on the task described above.";
    expect(describeCompaction({ content_text: resume, compaction: { pre_tokens: 516_045, post_tokens: 6_243 } })).toEqual({
      title: "Context compacted",
      detail: "516k → 6.2k tokens",
      micro: false,
      summary: resume,
    });
  });

  it("takes the summary from a folded summary row", () => {
    expect(describeCompaction({ content_text: "Conversation compacted" }, { content_text: SUMMARY }).summary).toBe(SUMMARY);
  });

  it("treats a short one-line note as a detail, not a summary", () => {
    expect(isCompactionSummaryText("Conversation compacted at checkpoint")).toBe(false);
    expect(describeCompaction({ content_text: "Conversation compacted at checkpoint" })).toMatchObject({
      detail: "Conversation compacted at checkpoint",
      summary: null,
    });
  });
});

describe("compaction rows in the timeline", () => {
  it("folds Claude's boundary and its summary row into one item", () => {
    const model = buildTimelineModel([
      event(1, {
        interaction_kind: "compaction_boundary",
        content_text: "Conversation compacted",
        compaction: { trigger: "manual", pre_tokens: 167_000, micro: false },
      }),
      event(2, { role: "user", interaction_kind: "compaction_boundary", content_text: SUMMARY }),
    ]);
    const compactions = model.items.filter((item) => item.kind === "compaction");
    expect(compactions).toHaveLength(1);
    const [item] = compactions;
    expect(item.kind === "compaction" && item.event.id).toBe(1);
    expect(item.kind === "compaction" && item.summary?.id).toBe(2);
    expect(model.eventIdToSelectionKey.get(2)).toBe("compaction:1");
  });

  it("keeps the numbers when they sit on the summary row (OpenCode)", () => {
    const items = [
      event(1, { interaction_kind: "compaction_boundary", content_text: "Conversation compacted" }),
      event(2, {
        interaction_kind: "compaction_boundary",
        content_text: SUMMARY,
        compaction: { pre_tokens: 151_200, post_tokens: 900, micro: false },
      }),
    ];
    const rows = presentTranscript({ items }).filter((row) => row.kind === "compaction");
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ subtitle: "151.2k → 900 tokens", body: SUMMARY });
  });

  it("keeps two separate compactions as two rows", () => {
    const model = buildTimelineModel([
      event(1, { interaction_kind: "compaction_boundary", content_text: SUMMARY }),
      event(2, { interaction_kind: "compaction_boundary", content_text: SUMMARY }),
    ]);
    expect(model.items.filter((item) => item.kind === "compaction")).toHaveLength(2);
  });

  it("never folds a microcompact into a full compaction", () => {
    const model = buildTimelineModel([
      event(1, { interaction_kind: "compaction_boundary", content_text: "Context microcompacted", compaction: { micro: true, tokens_saved: 9_000 } }),
      event(2, { interaction_kind: "compaction_boundary", content_text: SUMMARY }),
    ]);
    expect(model.items.filter((item) => item.kind === "compaction")).toHaveLength(2);
  });

  it("hands iOS the same title, detail and summary", () => {
    const items = [
      event(1, {
        interaction_kind: "compaction_boundary",
        content_text: "Conversation compacted",
        compaction: { trigger: "auto", pre_tokens: 167_000, post_tokens: 9_000, micro: false },
      }),
      event(2, { role: "user", interaction_kind: "compaction_boundary", content_text: SUMMARY }),
    ];
    const rows = presentTranscript({ items }).filter((row) => row.kind === "compaction");
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ title: "Context compacted", subtitle: "Auto · 167k → 9k tokens", body: SUMMARY });
  });
});
