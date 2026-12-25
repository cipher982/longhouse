import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";
import type { AgentEvent, AgentSessionProjectionItem } from "@/shared/api/agents";
import { presentTranscript } from "../presentTranscript";
import type { SubagentChild } from "../types";

function fixture(name: string): { projection: { items: AgentSessionProjectionItem[] } } {
  return JSON.parse(readFileSync(resolve(process.cwd(), "../tests/fixtures/transcript-payload", name), "utf8"));
}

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

const asJson = (value: unknown) => JSON.parse(JSON.stringify(value));

describe("presentTranscript hostile transcript", () => {
  it("equals the checked-in golden rows", () => {
    const rows = presentTranscript({ items: fixture("hostile-transcript.json").projection.items });
    const golden = JSON.parse(readFileSync(resolve(process.cwd(), "../tests/fixtures/transcript-payload/hostile-transcript.golden.json"), "utf8"));
    expect(asJson(rows)).toEqual(golden);
  });

  it("keeps the key semantics", () => {
    const rows = presentTranscript({ items: fixture("hostile-transcript.json").projection.items });
    expect(rows[0].kind).toBe("message");
    const activity = rows.find((row) => row.kind === "activityGroup");
    expect(activity?.calls?.length).toBe(4);
    expect(rows.some((row) => row.status === "orphan")).toBe(true);
  });
});

describe("presentTranscript row times", () => {
  it("dates a row, and each call in a group, by when it started", () => {
    const read = (id: number) => [
      ev({ id, role: "assistant", tool_name: "Read", tool_call_id: `c${id}`, tool_call_state: "completed", tool_input_json: { file_path: "a.ts" } }),
      ev({ id: id + 1, role: "tool", tool_name: "Read", tool_call_id: `c${id}`, tool_output_text: "ok" }),
    ];
    const items = [ev({ id: 1, role: "user", content_text: "Status?", item: { provider_time: "2026-11-15T09:59:00Z" } } as never), ...read(2), ...read(4)];
    const overlay = [{ row: { id: "s", kind: "submitted", body: "Next" }, createdAtMs: Date.parse("2026-11-15T10:01:00Z"), phase: "queued" }];
    const rows = presentTranscript({ items, overlay });
    const clock = (ms?: number) => new Date(ms!).toISOString().slice(11, 19);
    expect(rows.map((row) => [row.kind, clock(row.atMs)])).toEqual([["message", "09:59:00"], ["activityGroup", "10:00:02"], ["submitted", "10:01:00"]]);
    const work = { working: false, waiting: false } as never;
    expect(clock(presentTranscript({ items, overlay, work }).at(-1)?.live?.sinceMs ?? 0)).toBe("10:01:00");
    // At rest the line counts from the last result, not from when its call started.
    expect(clock(presentTranscript({ items, work }).at(-1)?.live?.sinceMs ?? 0)).toBe("10:00:05");
    expect(rows[1].calls?.map((call) => clock(call.atMs))).toEqual(["10:00:02", "10:00:04"]);
  });
});

describe("presentTranscript Claude fidelity (port of the Swift payload test)", () => {
  const subagents = [
    {
      session_id: "sub-1", provider: "claude", parent_tool_call_id: "toolu_agent_1", run_id: null,
      started_at: "2026-11-15T10:00:00Z", ended_at: null, user_messages: 1, assistant_messages: 2, tool_calls: 5,
      title: "Parent task", first_user_message_preview: null, last_visible_text_preview: null,
      agent_type: "general-purpose", description: "Audit runtime dock", is_fork: true, spawn_depth: 1,
      live_status: "running", duration_ms: 120_000, total_tokens: 54_000,
    },
    {
      session_id: "sub-2", provider: "claude", parent_tool_call_id: null, run_id: null,
      started_at: "2026-11-15T10:00:30Z", ended_at: null, user_messages: 1, assistant_messages: 1, tool_calls: 2,
      title: "Child task", first_user_message_preview: null, last_visible_text_preview: null,
      parent_agent_id: "sub-1", agent_type: "Explore", description: "Inspect Swift files", is_fork: false,
      spawn_depth: 2, live_status: "waiting", duration_ms: 45_000, total_tokens: 12_500,
    },
  ] as SubagentChild[];

  const items = [
    ev({ id: 1, role: "system", interaction_kind: "provider_reasoning", reasoning_withheld: true }),
    ev({ id: 2, role: "assistant", content_text: "Checking child subagent status.", message_phase: "commentary" }),
    ev({ id: 3, role: "assistant", tool_name: "Agent", tool_call_id: "toolu_agent_1", tool_call_state: "running",
      tool_input_json: { description: "Audit runtime dock", subagent_type: "general-purpose" },
      tool_output_text: "Working on sub-1 output", tool_intent: "Audit Claude subagent parity" }),
    ev({ id: 4, role: "system", content_text: "Agent finished", interaction_kind: "provider_notification",
      task_notification: { status: "completed", duration_ms: 5000, subagent_tokens: 12000 } }),
    ev({ id: 5, role: "system", content_text: "Waiting for 2 background agents to finish", interaction_kind: "provider_notification", waiting_background_agents: 2 }),
    ev({ id: 6, role: "system", content_text: "Overloaded", interaction_kind: "provider_notification",
      api_error: { message: "Overloaded", retry_attempt: 1, max_retries: 3 } }),
    ev({ id: 7, role: "assistant", content_text: "Done.", message_phase: "final_answer",
      turn_end: { duration_ms: 12000, ended_at: "2026-11-15T10:02:00Z", outcome: "completed", stop_hook_summary: "All clean" } }),
  ];

  it("carries the new signals and nested subagents", () => {
    const rows = presentTranscript({ items, subagents, now: new Date("2026-11-15T12:00:00Z"), locale: "en-US", timeZone: "UTC" });
    expect(rows.length).toBe(7);
    expect(rows[0].reasoningWithheld).toBe(true);
    expect(rows[1].phase).toBe("commentary");
    expect(rows[2].toolIntent).toBe("Audit Claude subagent parity");
    expect(rows[2].startedAtMs).toBeTypeOf("number");
    expect(rows[2].output).toBe("Working on sub-1 output");
    expect(rows[2].subagents?.map((s) => s.sessionId)).toEqual(["sub-1", "sub-2"]);
    expect(rows[2].subagents?.map((s) => s.depth ?? 0)).toEqual([0, 1]);
    expect(rows[2].subagents?.[0].isFork).toBe(true);
    expect(rows[3].taskNotification).toBeTruthy();
    expect(rows[4].waitingBackgroundAgents).toBe(2);
    expect(rows[5].apiError).toBeTruthy();
    expect(rows[6].turnEnd).toEqual({ label: "Worked for 12s", doneAt: expect.stringMatching(/^Turn finished 10:02.AM · All clean$/) });
  });

  it("flags the tool row that trails commentary (narration)", () => {
    const rows = presentTranscript({ items, subagents });
    expect(rows[1].narrationTrail).toBeUndefined();
    expect(rows[2].narrationTrail).toBe(true);
    expect(rows[6].narrationTrail).toBeUndefined();
  });
});

describe("presentTranscript policies", () => {
  it("marks a call the server served as failed, with or without output", () => {
    const rows = presentTranscript({
      items: [
        ev({ id: 1, role: "assistant", tool_name: "run_command", tool_call_id: "c1", tool_call_state: "failed",
          tool_input_json: { CommandLine: "make deploy" } }),
        ev({ id: 2, role: "tool", tool_call_id: "c1", tool_output_text: "boom" }),
        ev({ id: 3, role: "assistant", content_text: "Retrying." }),
        ev({ id: 4, role: "assistant", tool_name: "run_command", tool_call_id: "c2", tool_call_state: "failed",
          tool_input_json: { CommandLine: "make deploy" } }),
        ev({ id: 5, role: "tool", tool_call_id: "c2", tool_output_text: "" }),
      ],
    });
    const tools = rows.filter((row) => row.kind === "tool");
    expect(tools.map((row) => row.status)).toEqual(["failed", "failed"]);
  });

  it("marks only plan-writing calls as plans", () => {
    const steps = { steps: [{ title: "Build", status: "completed" }] };
    const rows = presentTranscript({
      items: [
        ev({ id: 1, role: "assistant", tool_name: "update_steps", tool_call_id: "p", tool_call_state: "completed", tool_input_json: steps }),
        ev({ id: 2, role: "tool", tool_call_id: "p", tool_output_text: "" }),
        ev({ id: 3, role: "assistant", content_text: "Next." }),
        ev({ id: 4, role: "assistant", tool_name: "run_workflow", tool_call_id: "w", tool_call_state: "completed", tool_input_json: steps }),
        ev({ id: 5, role: "tool", tool_call_id: "w", tool_output_text: "ok" }),
      ],
    });
    const tools = rows.flatMap((row) => (row.kind === "tool" ? [row] : (row.steps ?? []).filter((step) => step.kind === "tool")));
    expect(tools.map((row) => Boolean(row.plan))).toEqual([true, false]);
  });

  it("collapses consecutive wake notices into one counted row", () => {
    const wake = (id: number) => ev({ id, role: "user", content_text: `job ${id} done`, input_origin: { authored_via: "terminal", origin: "wake" } });
    const rows = presentTranscript({ items: [wake(1), wake(2), wake(3), ev({ id: 4, role: "assistant", content_text: "ok" }), wake(5)] });
    expect(rows.map((r) => r.id)).toEqual(["user:3", "prose:4", "user:5"]);
    expect(rows[0].body).toBe("job 3 done (3 updates)");
    expect(rows[0].wake).toBe(true);
  });

  it("truncates tool output while keeping long replies intact", () => {
    const long = Array.from({ length: 700 }, (_, i) => `line ${i}`).join("\n");
    const rows = presentTranscript({
      items: [
        ev({ id: 1, role: "assistant", content_text: long }),
        ev({ id: 2, role: "assistant", tool_name: "Write", tool_call_id: "c" }),
        ev({ id: 3, role: "tool", tool_call_id: "c", tool_output_text: "x".repeat(13_000) }),
      ],
    });
    expect(rows[0].collapsed).toBe(false);
    expect(rows[0].body).toBe(long);
    expect(rows[1].output?.endsWith("\n... truncated in iOS transcript ...")).toBe(true);
    expect(rows[1].output?.length).toBe(12_000 + "\n... truncated in iOS transcript ...".length);
  });

  it("uses the Failed and Interrupted turn-end verbs", () => {
    const end = (outcome: string) => presentTranscript({
      items: [ev({ id: 1, role: "assistant", content_text: "x", turn_end: { duration_ms: 65_000, ended_at: "2026-11-15T10:02:00Z", outcome } })],
      now: new Date("2026-11-15T12:00:00Z"), locale: "en-US", timeZone: "UTC",
    })[0].turnEnd;
    expect(end("error")?.label).toBe("Failed after 1m 5s");
    expect(end("interrupted")?.label).toBe("Interrupted after 1m 5s");
    expect(end("interrupted")?.doneAt).toMatch(/^stopped 10:02/);
  });

  it("says what kept running when the loop stopped with background work left", () => {
    // Antigravity writes no count: the server reads it from the transcript's tasks.
    const turnEnd = presentTranscript({
      items: [ev({ id: 1, role: "assistant", content_text: "Raycasting.", turn_end: {
        duration_ms: 0, ended_at: "2026-12-10T05:09:32Z", outcome: "completed",
        pending_background: { count: 2, kinds: { shell: 2 }, summary: "2 commands" },
      } })],
      now: new Date("2026-12-10T12:00:00Z"), locale: "en-US", timeZone: "UTC",
    })[0].turnEnd;
    expect(turnEnd?.tone).toBe("pending");
    expect(turnEnd?.doneAt).toBe("Turn ended 5:09 AM · 2 commands kept running");
    expect(turnEnd?.doneAt).not.toContain("Turn finished");
    // An interrupted turn kept nothing running, whatever was counted.
    const stopped = presentTranscript({
      items: [ev({ id: 1, role: "assistant", content_text: "x", turn_end: {
        duration_ms: 0, ended_at: "2026-12-10T05:09:32Z", outcome: "interrupted",
        pending_background: { count: 2, kinds: { shell: 2 }, summary: "2 commands" },
      } })],
      now: new Date("2026-12-10T12:00:00Z"), locale: "en-US", timeZone: "UTC",
    })[0].turnEnd;
    expect(stopped?.doneAt).not.toContain("kept running");
  });

  it("names Claude's shells beside the agents it counted itself", () => {
    // The server merges Claude's own agent count with the sealed shell count.
    const turnEnd = presentTranscript({
      items: [ev({ id: 1, role: "assistant", content_text: "Started both.", turn_end: {
        duration_ms: 9000, ended_at: "2026-12-10T05:09:32Z", outcome: "completed",
        pending_background_agents: 3,
        pending_background: { count: 4, kinds: { subagent: 3, shell: 1 }, summary: "3 agents and 1 command" },
      } })],
      now: new Date("2026-12-10T12:00:00Z"), locale: "en-US", timeZone: "UTC",
    })[0].turnEnd;
    expect(turnEnd?.doneAt).toBe("Turn ended 5:09 AM · 3 agents and 1 command kept running");
  });
});

describe("presentTranscript lite pages", () => {
  const lite = JSON.parse(
    readFileSync(resolve(process.cwd(), "../tests/fixtures/session-detail/lite-mobile-tail.json"), "utf8"),
  ) as { projection: { items: AgentSessionProjectionItem[] } };
  const rowFor = (rows: ReturnType<typeof presentTranscript>, cursor: string) =>
    rows.find((row) => row.bodyCursors?.includes(cursor));

  it("a cut row carries its body cursors until the bodies load", () => {
    const rows = presentTranscript({ items: lite.projection.items });
    const row = rowFor(rows, "cursor-3");
    expect(row?.bodyCursors?.slice(0, 2)).toEqual(["cursor-3", "cursor-4"]);
    expect(row?.bodyState).toBe("preview");

    const loading = presentTranscript({ items: lite.projection.items, liteBodies: { loading: new Set(["cursor-3"]) } });
    expect(rowFor(loading, "cursor-3")?.bodyState).toBe("loading");

    const failed = presentTranscript({ items: lite.projection.items, liteBodies: { failed: new Set(["cursor-3"]) } });
    expect(rowFor(failed, "cursor-3")?.bodyState).toBe("failed");

    const gone = presentTranscript({
      items: lite.projection.items,
      liteBodies: { unavailable: new Set(row?.bodyCursors ?? []) },
    });
    expect(rowFor(gone, "cursor-3")?.bodyState).toBe("unavailable");
  });

  it("binds a workflow run named only in a loaded body", () => {
    const items = [
      {
        kind: "event",
        event: {
          id: 1,
          role: "assistant",
          timestamp: "2026-11-16T10:00:00Z",
          tool_name: "Workflow",
          tool_call_id: "call-w",
          tool_input_json: { prompt: "audit" },
        },
      },
      {
        kind: "event",
        event: {
          id: 2,
          role: "tool",
          timestamp: "2026-11-16T10:00:05Z",
          tool_call_id: "call-w",
          tool_output_text: "Started the audit…",
          tool_output_truncated: true,
          lite_body: { session_id: "s", cursor: "cursor-w" },
        },
      },
    ] as unknown as AgentSessionProjectionItem[];
    const child = {
      session_id: "child-1",
      provider: "claude",
      parent_tool_call_id: null,
      run_id: "run-7",
      description: "Audit worker",
    };
    const preview = presentTranscript({ items, subagents: [child] });
    expect(preview.some((row) => row.subagents?.length)).toBe(false);

    const loaded = presentTranscript({
      items,
      subagents: [child],
      liteBodies: {
        bodies: new Map([
          [
            "cursor-w",
            {
              id: 2,
              cursor: "cursor-w",
              tool_output_text: "Started the audit\nTranscript dir: /tmp/x/subagents/workflows/run-7",
            } as never,
          ],
        ]),
      },
    });
    expect(loaded.some((row) => row.subagents?.some((agent) => agent.sessionId === "child-1"))).toBe(true);
    expect(loaded.some((row) => row.bodyCursors?.includes("cursor-w"))).toBe(false);
  });

  it("a loaded body replaces the preview and drops the cursor", () => {
    const whole = "the whole output";
    const rows = presentTranscript({
      items: lite.projection.items,
      liteBodies: {
        bodies: new Map([
          ["cursor-3", { id: "evt-3", cursor: "cursor-3", tool_input_json: { command: "rg -n" } } as never],
          ["cursor-4", { id: "evt-4", cursor: "cursor-4", tool_output_text: whole } as never],
        ]),
      },
    });
    expect(rowFor(rows, "cursor-3")).toBeUndefined();
    expect(rowFor(rows, "cursor-4")).toBeUndefined();
    const outputs = rows.flatMap((row) => [row.output, ...row.calls.map((call) => call.output)]);
    expect(outputs).toContain(whole);
  });
});

describe("presentTranscript user images", () => {
  const sent = {
    authored_via: "longhouse",
    client_request_id: "r1",
    attachments: [{ filename: "image.webp", mime_type: "image/webp", byte_size: 1, url: "/api/sessions/s/input-attachments/r1/0" }],
    attachment_count: 1,
  } as AgentEvent["input_origin"];
  const recorded = [
    {
      sha256: "abc123def456abc123def456abc123def456abc123def456abc123def456abcd",
      media_state: "present",
      mime_type: "image/webp",
      blob_url: "/api/media/abc/blob",
      thumb_url: "/api/media/abc/thumb",
    },
  ] as AgentEvent["media_refs"];

  it("shows a Longhouse-sent image once when the provider transcript also recorded it", () => {
    const [row] = presentTranscript({
      items: [ev({ id: 1, role: "user", content_text: "look\n\n[image attached: image/webp]", input_origin: sent, media_refs: recorded })],
      serverUrl: "https://h",
    });
    expect(row.media?.map((ref) => ref.url)).toEqual(["https://h/api/media/abc/thumb"]);
    expect(row.attachmentThumbs).toBeUndefined();
    expect(row.body).toBe("look");
  });

  it("pairs the native upload with its archive and hides a missing duplicate", () => {
    const project = (media_refs: AgentEvent["media_refs"]) => presentTranscript({
      items: [ev({ id: 1, role: "user", content_text: "photo", input_origin: sent, media_refs })],
      serverUrl: "lh-media://server",
    })[0];
    const upload = "lh-media://server/api/sessions/s/input-attachments/r1/0";
    expect(project(recorded).media?.[0].uploadUrl).toBe(upload);
    const missing = project([{ ...recorded![0], media_state: "missing" }]);
    expect(missing.media).toBeUndefined();
    expect(missing.attachmentThumbs).toEqual([upload]);
  });

  it("keeps the upload thumb when the transcript has no copy of the image", () => {
    const [row] = presentTranscript({
      items: [ev({ id: 1, role: "user", content_text: "look", input_origin: sent })],
      serverUrl: "https://h",
    });
    expect(row.media).toBeUndefined();
    expect(row.attachmentThumbs).toEqual(["https://h/api/sessions/s/input-attachments/r1/0"]);
  });
  it("counts a send's images from the served count once their bytes expired", () => {
    const [row] = presentTranscript({
      items: [
        ev({
          id: 1,
          role: "user",
          content_text: "look",
          input_origin: { authored_via: "longhouse", attachments: [], attachment_count: 2 } as AgentEvent["input_origin"],
        }),
      ],
      serverUrl: "https://h",
    });
    expect(row.body).toBe("look");
    expect(row.attachedImages).toBe(2);
    expect(row.attachmentThumbs).toBeUndefined();
  });
});

describe("presentTranscript continuation seams", () => {
  it("projects seam dividers and isolates tool_call_id pairing across segments", () => {
    const items: AgentSessionProjectionItem[] = [
      {
        ...ev({
          id: 1,
          role: "assistant",
          tool_name: "Bash",
          tool_call_id: "shared-call-1",
          tool_input_json: { command: "echo parent" },
          tool_call_state: "dropped",
        }),
        session_id: "seg-parent",
      } as AgentSessionProjectionItem,
      {
        kind: "seam",
        session_id: "seg-child",
        timestamp: "2026-11-15T10:01:00Z",
        event: null,
        action: null,
        continued_from_session_id: "seg-parent",
        continuation_kind: "continuation",
        origin_label: "workstation-b",
        parent_origin_label: "laptop-a",
        parent_continuation_kind: null,
        branched_from_event_id: null,
      } as unknown as AgentSessionProjectionItem,
      {
        ...ev({
          id: 2,
          role: "tool",
          tool_name: "Bash",
          tool_call_id: "shared-call-1",
          tool_output_text: "child output",
        }),
        session_id: "seg-child",
      } as AgentSessionProjectionItem,
    ];

    const rows = presentTranscript({ items });
    const seam = rows.find((row) => row.kind === "seam");
    expect(seam).toMatchObject({
      kind: "seam",
      title: "Continued on workstation-b",
      subtitle: "Moved from laptop-a",
    });
    // The parent's dropped tool call must NOT absorb the child's tool result even though both used "shared-call-1".
    const toolRows = rows.filter((row) => row.kind === "tool");
    expect(toolRows).toHaveLength(2);
    expect(toolRows[0]?.output ?? "").not.toContain("child output");
    expect(toolRows[1]?.output).toContain("child output");
  });
});
