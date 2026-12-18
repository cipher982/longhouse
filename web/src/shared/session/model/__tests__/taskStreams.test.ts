// A Claude Monitor that fires many times reads as one row per task (session
// 724880a0 on 2026-12-04 showed 23 identical rows after one reply).
import { describe, expect, it } from "vitest";
import type { AgentEvent, AgentSessionProjectionItem } from "@/shared/api/agents";
import { buildTimelineModel } from "../timelineModel";
import { presentTranscript } from "../presentTranscript";
import { summarizeTaskStream } from "../providerNotice";
import { providerNotification } from "@/embeds/ios-transcript/rows";

let clock = 0;
function item(partial: Partial<AgentEvent> & { id: number; role: string }): AgentSessionProjectionItem {
  clock += 1;
  const event = {
    content_text: null,
    tool_input_json: null,
    tool_output_text: null,
    tool_call_id: null,
    timestamp: `2026-12-04T17:${String(40 + clock).padStart(2, "0")}:00Z`,
    in_active_context: true,
    ...partial,
  } as AgentEvent;
  return { kind: "event", event, timestamp: event.timestamp } as unknown as AgentSessionProjectionItem;
}

function monitor(id: number, taskId: string, label: string, text: string | null, extra: Record<string, unknown> = {}) {
  return item({
    id,
    role: "system",
    interaction_kind: "provider_notification",
    content_text: `Monitor event: "${label}"`,
    task_notification: {
      task_id: taskId,
      summary: `Monitor event: "${label}"`,
      source: "queue_operation",
      stream_kind: "monitor",
      stream_label: label,
      ...(text === null ? {} : { event: text }),
      ...extra,
    },
  });
}

const H100 = "[colab_lane] GPU H100 unavailable (rc=1); trying next candidate...";

function session(): AgentSessionProjectionItem[] {
  clock = 0;
  return [
    item({ id: 1, role: "assistant", content_text: "Started the lane pilot; watching it." }),
    monitor(2, "lane", "lane.py alpasim pilot progress", H100),
    monitor(3, "a100", "A100 AlpaSim pilot progress", "__RX_RC__"),
    monitor(4, "lane", "lane.py alpasim pilot progress", H100),
    monitor(5, "lane", "lane.py alpasim pilot progress", "Traceback (most recent call last)\nColabRequestError: Failed to issue request POST"),
    monitor(6, "lane", "lane.py alpasim pilot progress", H100),
    item({ id: 7, role: "assistant", content_text: "Allocation keeps failing; switching to A100." }),
    monitor(8, "lane", "lane.py alpasim pilot progress", "[colab_lane] GPU A100 unavailable (rc=1); trying next candidate..."),
  ];
}

describe("task streams", () => {
  it("groups a task's notices between two messages and keeps the row at its first notice", () => {
    const model = buildTimelineModel(session());
    const rows = model.items.map((entry) =>
      entry.kind === "provider_notification"
        ? `${entry.event.id}:${(entry.stream ?? [entry.event]).map((e) => e.id).join(",")}`
        : `${entry.kind}:${"event" in entry ? entry.event.id : ""}`,
    );
    expect(rows).toEqual(["message:1", "2:2,4,5,6", "3:3", "message:7", "8:8"]);
  });

  it("opens the task's row from a link to any of its events", () => {
    const model = buildTimelineModel(session());
    for (const id of [2, 4, 5, 6]) {
      expect(model.eventIdToSelectionKey.get(id)).toBe("provider_notification:2");
      expect(model.eventIdToRowId.get(id)).toBe("event-2");
    }
    expect(model.eventIdToRowId.get(3)).toBe("event-3");
  });

  it("groups consecutive all-tasks-stopped notices into one seam row", () => {
    clock = 0;
    const stopped = (id: number, reason: string) =>
      item({
        id,
        role: "system",
        interaction_kind: "provider_notification",
        task_notification: {
          task_id: "*",
          status: "cancelled",
          source: "antigravity_all_tasks_stopped",
          reason,
        },
      });
    const model = buildTimelineModel([stopped(1, "user force cancellation"), stopped(2, "server restart")]);
    expect(model.items).toHaveLength(1);
    const seam = model.items[0];
    expect(seam.kind).toBe("provider_notification");
    if (seam.kind !== "provider_notification") throw new Error("not a notice");
    expect(seam.stream?.map((event) => event.id)).toEqual([1, 2]);
    expect(model.eventIdToSelectionKey.get(2)).toBe("provider_notification:1");
    expect(model.eventIdToRowId.get(2)).toBe("event-1");
  });

  it("draws a routine stop-notice pair on iOS as one quiet row with the raw text, and a mixed pair as before", () => {
    clock = 0;
    const stopped = (id: number, reason: string, routine: boolean) =>
      item({
        id,
        role: "system",
        interaction_kind: "provider_notification",
        content_text: `[Notice] All your subagents and background tasks have been stopped due to ${reason}.`,
        task_notification: {
          task_id: "*",
          status: "cancelled",
          source: "antigravity_all_tasks_stopped",
          reason,
          ...(routine ? { routine: true } : {}),
        },
      });
    const quiet = presentTranscript({
      items: [stopped(1, "user force cancellation", true), stopped(2, "server restart", true)],
    }).filter((row) => row.kind === "providerNotification");
    expect(quiet).toHaveLength(1);
    expect(quiet[0].routineNotices).toHaveLength(2);
    const html = providerNotification(quiet[0]);
    expect(html).toContain('data-testid="session-routine-notices"');
    expect(html).toContain("2 notices · agy restarted between turns");
    expect(html).toContain("stopped due to user force cancellation");
    expect(html).not.toContain("task-notice-dot");

    clock = 0;
    const loud = presentTranscript({
      items: [stopped(1, "user force cancellation", false), stopped(2, "server restart", true)],
    }).filter((row) => row.kind === "providerNotification");
    expect(loud[0].routineNotices).toBeUndefined();
    expect(providerNotification(loud[0])).not.toContain("session-routine-notices");
  });

  it("one record batching a Monitor's events is that Monitor's stream; a batch of several tasks is not", () => {
    clock = 0;
    const batch = monitor(1, "lane", "lane", "round 1", {
      additional_items: [
        { task_id: "lane", event: "round 2" },
        { task_id: "lane", event: "round 2" },
      ],
      omitted_items: 1,
    });
    const mixed = item({
      id: 2,
      role: "system",
      interaction_kind: "provider_notification",
      task_notification: { task_id: "a", status: "completed", additional_items: [{ task_id: "b", status: "completed" }] },
    });
    const model = buildTimelineModel([batch, mixed]);
    const [lane, other] = model.items;
    if (lane.kind !== "provider_notification" || other.kind !== "provider_notification") throw new Error("notices");
    expect(lane.stream?.map((e) => e.id)).toEqual([1]);
    expect(other.stream).toBeUndefined();
    const summary = summarizeTaskStream(lane.stream ?? []);
    expect(summary.count).toBe(4);
    expect(summary.entries.map((entry) => [entry.id, entry.line, entry.repeat])).toEqual([
      ["1", "round 1", 1],
      ["1:1", "round 2", 2],
    ]);
  });

  it("a call between two notices ends the group", () => {
    clock = 0;
    const model = buildTimelineModel([
      monitor(1, "lane", "lane", "a"),
      item({ id: 2, role: "assistant", tool_name: "Bash", tool_call_id: "c1", tool_input_json: { command: "ls" } }),
      item({ id: 3, role: "tool", tool_call_id: "c1", tool_output_text: "ok" }),
      monitor(4, "lane", "lane", "b"),
    ]);
    const notices = model.items.filter((entry) => entry.kind === "provider_notification");
    expect(notices.map((entry) => (entry.kind === "provider_notification" ? entry.stream?.length ?? 1 : 0))).toEqual([1, 1]);
  });

  it("summarizes the task: count, newest line, repeats and multi-line events", () => {
    const model = buildTimelineModel(session());
    const lane = model.items[1];
    if (lane.kind !== "provider_notification" || !lane.stream) throw new Error("expected a stream");
    const summary = summarizeTaskStream(lane.stream);
    expect(summary.kind).toBe("Monitor");
    expect(summary.label).toBe("lane.py alpasim pilot progress");
    expect(summary.count).toBe(4);
    expect(summary.latest).toBe(H100);
    expect(summary.entries.map((entry) => [entry.line, entry.repeat, entry.body !== null])).toEqual([
      [H100, 2, false],
      ["ColabRequestError: Failed to issue request POST", 1, true],
      [H100, 1, false],
    ]);
  });

  it("takes the task's end from its last notice with a status", () => {
    const summary = summarizeTaskStream([
      { id: 1, timestamp: "2026-12-04T18:00:00Z", task_notification: { task_id: "t", event: "tick", stream_kind: "monitor", stream_label: "x" } },
      { id: 2, timestamp: "2026-12-04T18:10:00Z", task_notification: { task_id: "t", status: "failed", summary: 'Monitor "x" stream ended' } },
    ]);
    expect(summary.status).toBe("failed");
    expect(summary.failed).toBe(1);
    expect(summary.entries.map((entry) => entry.line)).toEqual(["tick", 'Monitor "x" stream ended']);
  });

  it("keeps a task's own output: a completed notice opens to its result", () => {
    const summary = summarizeTaskStream([
      { id: 1, timestamp: "2026-12-04T18:00:00Z", task_notification: { task_id: "t", event: "tick", stream_kind: "monitor", stream_label: "x" } },
      { id: 2, timestamp: "2026-12-04T18:10:00Z", task_notification: { task_id: "t", status: "completed", summary: 'Background command "x" completed (exit code 0)', result: "all 12 green" } },
    ]);
    expect(summary.entries[1]).toMatchObject({ line: "x (exit 0)", body: "all 12 green" });
  });

  it("names a task from its summary when the stored notice predates stream_label", () => {
    // Session 724880a0 as served on 2026-12-04: 23 notices, summary only.
    const old = (id: number) => ({
      id,
      timestamp: "2026-12-04T17:48:00Z",
      task_notification: { task_id: "bhpflwe8p", source: "queue_operation", summary: 'Monitor event: "lane.py alpasim pilot progress"' },
    });
    const summary = summarizeTaskStream([old(1), old(2), old(3)]);
    expect([summary.kind, summary.label, summary.count]).toEqual(["Monitor", "lane.py alpasim pilot progress", 3]);
    expect(summary.entries).toHaveLength(1);
    expect(summary.entries[0].repeat).toBe(3);
    expect(summary.latest).toBeNull();
  });

  it("gives a lone Monitor event its text behind a tap", () => {
    const summary = summarizeTaskStream([
      { id: 1, timestamp: "2026-12-04T18:00:00Z", task_notification: { task_id: "t", event: "only one" } },
    ]);
    expect(summary.count).toBe(1);
    expect(summary.latest).toBe("only one");
  });

  it("renders one iOS row per task with every event", () => {
    const rows = presentTranscript({ items: session(), now: new Date("2026-12-04T19:00:00Z"), locale: "en-US", timeZone: "UTC" });
    const streams = rows.filter((row) => row.taskStream);
    expect(streams).toHaveLength(1);
    const lane = streams[0];
    expect(lane.id).toBe("provider-notification:2");
    expect(lane.taskStream).toMatchObject({ kind: "Monitor", count: 4, latest: H100, omitted: 0 });
    expect(rows.filter((row) => row.kind === "providerNotification")).toHaveLength(3);
    const html = providerNotification(lane);
    expect(html).toContain('data-testid="session-task-stream"');
    expect(html).toContain("4 events");
    // A closed <details> shows only its summary, so the newest line lives there.
    const summaryHtml = html.slice(html.indexOf("<summary>"), html.indexOf("</summary>"));
    expect(summaryHtml).toContain("task-stream-latest");
    expect(html).toContain("×2");
    expect(html).toContain(`data-open-key="provider-notification:2:5"`);
    expect(html).toContain("ColabRequestError: Failed to issue request POST");
  });
});
