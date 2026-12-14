import { describe, expect, it } from "vitest";
import { render, screen } from "@testing-library/react";
import { PlanPips, PlanStepList, summarizePlan } from "../SessionPlan";
import { planFromToolInput } from "@/shared/session/model/planSteps";
import { buildTimelineModel, isActivityEligible } from "@/shared/session/model/timelineModel";
import type { AgentSession, AgentSessionProjectionItem, SessionChecklist } from "@/shared/api/agents";

function makeChecklist(overrides: Partial<SessionChecklist> = {}): SessionChecklist {
  return {
    items: [
      { id: "1", title: "Kill livelocked git fetch", status: "completed" },
      { id: "2", title: "Gate Kopia backup on battery", status: "in_progress" },
      { id: "3", title: "Check Low Power Mode", status: "pending" },
    ],
    counts: { total: 3, done: 1, in_progress: 1 },
    current_title: "Gate Kopia backup on battery",
    updated_at: "2026-11-28T16:22:25Z",
    provider_tool: "update_steps",
    state: "active",
    ...overrides,
  };
}

describe("summarizePlan and PlanPips", () => {
  it("counts completed steps only and names the current step", () => {
    const plan = summarizePlan(makeChecklist());
    expect(plan?.done).toBe(1);
    expect(plan?.total).toBe(3);
    expect(plan?.countLabel).toBe("1/3");
    expect(plan?.progressLabel).toBe("1 of 3 done");
    expect(plan?.currentLabel).toBe("Gate Kopia backup on battery");

    render(<PlanPips checklist={makeChecklist()} />);
    const segments = screen
      .getByTestId("session-goal-plan-pips")
      .querySelectorAll(".session-plan__seg");
    expect(
      Array.from(segments, (segment) => segment.className.replace("session-plan__seg session-plan__seg--", "")),
    ).toEqual(["completed", "in_progress", "pending"]);
  });

  it("never counts in-progress steps as done and keeps every parallel step", () => {
    const plan = summarizePlan(
      makeChecklist({
        items: [
          { title: "Audit the previous commit", status: "in_progress" },
          { title: "Profile the build cache", status: "in_progress" },
          { title: "Check the alert dashboard", status: "pending" },
        ],
        counts: { total: 3, done: 0, in_progress: 2 },
        current_title: "Audit the previous commit",
      }),
    );
    expect(plan?.done).toBe(0);
    expect(plan?.countLabel).toBe("0/3");
    expect(plan?.progressLabel).toBe("0 of 3 done");
    expect(plan?.currentLabel).toBe("Audit the previous commit");
    expect(plan?.moreRunning).toBe(1);
  });

  it("reads a complete plan and hides stale or empty checklists", () => {
    const complete = summarizePlan(
      makeChecklist({
        items: [
          { title: "Step A", status: "completed" },
          { title: "Step B", status: "completed" },
        ],
        counts: { total: 2, done: 2, in_progress: 0 },
        current_title: null,
        state: "complete",
      }),
    );
    expect(complete?.progressLabel).toBe("All 2 done");
    expect(complete?.currentLabel).toBeNull();
    expect(summarizePlan(makeChecklist({ state: "stale" }))).toBeNull();
    expect(summarizePlan(null)).toBeNull();
  });

  it("marks failed steps", () => {
    const plan = summarizePlan(
      makeChecklist({
        items: [
          { title: "Patch config", status: "failed" },
          { title: "Redeploy", status: "skipped" },
        ],
        counts: { total: 2, done: 0 },
        current_title: null,
      }),
    );
    expect(plan?.failed).toBe(true);
  });
});

describe("PlanStepList", () => {
  it("reads each provider's plan call as steps", () => {
    expect(
      planFromToolInput({ steps: [{ status: "done", title: "Audit" }, { status: "in_progress", title: "Inspect" }] })?.items,
    ).toEqual([
      { id: null, title: "Audit", status: "done", active_title: null, group: null },
      { id: null, title: "Inspect", status: "in_progress", active_title: null, group: null },
    ]);
    expect(
      planFromToolInput({ todos: [{ content: "Run tests", status: "in_progress", activeForm: "Running tests" }] })?.items[0],
    ).toMatchObject({ title: "Run tests", active_title: "Running tests" });
    const codex = planFromToolInput({ explanation: "Two passes", plan: [{ step: "Draft", status: "completed" }] });
    expect(codex?.explanation).toBe("Two passes");
    expect(codex?.items[0]).toMatchObject({ title: "Draft", status: "completed" });
    expect(planFromToolInput({ Action: "kill", TaskId: "c/task-1" })).toBeNull();
    expect(planFromToolInput({ steps: [] })).toBeNull();

    render(<PlanStepList items={codex!.items} explanation={codex!.explanation} inline />);
    expect(screen.getByLabelText("Draft, done")).toBeInTheDocument();
    expect(screen.getByText("Two passes")).toBeInTheDocument();
  });

  it("renders failed and skipped steps with their status labels", () => {
    const checklist = makeChecklist({
      items: [
        { title: "Patch config", status: "failed" },
        { title: "Redeploy", status: "skipped" },
      ],
      counts: { total: 2, done: 0 },
      current_title: null,
    });
    render(<PlanStepList items={checklist.items} />);
    expect(screen.getByLabelText("Patch config, failed")).toBeInTheDocument();
    expect(screen.getByLabelText("Redeploy, skipped")).toBeInTheDocument();
  });

  it("keeps update_steps out of collapsed activity groups so it never counts as 'other commands'", () => {
    const items: AgentSessionProjectionItem[] = [
      {
        kind: "event",
        session_id: "s1",
        timestamp: "2026-11-28T16:20:07Z",
        event: {
          id: 1,
          role: "assistant",
          content_text: null,
          tool_name: "update_steps",
          tool_input_json: {
            steps: [
              { status: "done", title: "Kill git fetch" },
              { status: "in_progress", title: "Gate Kopia" },
            ],
          },
          tool_output_text: null,
          tool_call_id: "antigravity-1-0",
          tool_intent: "1/2 · Gate Kopia",
          timestamp: "2026-11-28T16:20:07Z",
          in_active_context: true,
        },
      },
      {
        kind: "event",
        session_id: "s1",
        timestamp: "2026-11-28T16:20:08Z",
        event: {
          id: 2,
          role: "tool",
          content_text: null,
          tool_name: "update_steps",
          tool_input_json: null,
          tool_output_text: "OK",
          tool_call_id: "antigravity-1-0",
          timestamp: "2026-11-28T16:20:08Z",
          in_active_context: true,
        },
      },
      {
        kind: "event",
        session_id: "s1",
        timestamp: "2026-11-28T16:20:09Z",
        event: {
          id: 3,
          role: "assistant",
          content_text: null,
          tool_name: "read_file",
          tool_input_json: { Path: "/tmp/a.md" },
          tool_output_text: null,
          tool_call_id: "antigravity-1-1",
          timestamp: "2026-11-28T16:20:09Z",
          in_active_context: true,
        },
      },
      {
        kind: "event",
        session_id: "s1",
        timestamp: "2026-11-28T16:20:10Z",
        event: {
          id: 4,
          role: "tool",
          content_text: null,
          tool_name: "read_file",
          tool_input_json: null,
          tool_output_text: "hello",
          tool_call_id: "antigravity-1-1",
          timestamp: "2026-11-28T16:20:10Z",
          in_active_context: true,
        },
      },
      {
        kind: "event",
        session_id: "s1",
        timestamp: "2026-11-28T16:20:11Z",
        event: {
          id: 5,
          role: "assistant",
          content_text: null,
          tool_name: "read_file",
          tool_input_json: { Path: "/tmp/b.md" },
          tool_output_text: null,
          tool_call_id: "antigravity-1-2",
          timestamp: "2026-11-28T16:20:11Z",
          in_active_context: true,
        },
      },
      {
        kind: "event",
        session_id: "s1",
        timestamp: "2026-11-28T16:20:12Z",
        event: {
          id: 6,
          role: "tool",
          content_text: null,
          tool_name: "read_file",
          tool_input_json: null,
          tool_output_text: "world",
          tool_call_id: "antigravity-1-2",
          timestamp: "2026-11-28T16:20:12Z",
          in_active_context: true,
        },
      },
    ];

    const model = buildTimelineModel(items);
    expect(model.items[0]?.kind).toBe("tool");
    if (model.items[0]?.kind === "tool") {
      expect(model.items[0].interaction.toolName).toBe("update_steps");
      expect(isActivityEligible(model.items[0].interaction)).toBe(false);
    }
    expect(model.items[1]?.kind).toBe("activity_group");
    if (model.items[1]?.kind === "activity_group") {
      expect(model.items[1].group.interactions).toHaveLength(2);
    }
    const _typeCheck: AgentSession["checklist"] = makeChecklist();
    expect(_typeCheck?.counts.total).toBe(3);
  });
});
