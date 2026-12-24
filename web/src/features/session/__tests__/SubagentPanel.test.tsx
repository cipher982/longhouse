import { fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { TestRouter } from "@/shared/test/test-utils";
import type { SessionSubagent, SubagentReference } from "@/shared/api/agents";
import { InlineAgents, OpenSubagents, useSubagentPanel } from "../SubagentPanel";
import { buildSubagentTaskMap } from "../timeline/timelineHelpers";
import { subagentLiveTone, summarizeSubagents } from "@/shared/session/model/subagents";
import { followWorkers, isActiveWorker, subagentRoster, withWorkerStatuses } from "../subagentRoster";

function worker(id: string, fields: Partial<SessionSubagent> = {}): SessionSubagent {
  return {
    session_id: id, provider_session_id: "agent-" + id, provider: "claude",
    parent_tool_call_id: "call-" + id, run_id: null, started_at: null,
    ended_at: null, last_activity_at: null, user_messages: 1, assistant_messages: 0,
    tool_calls: 0, title: "Worker " + id, last_visible_text_preview: null,
    first_user_message_preview: null, ...fields,
  };
}

const references: SubagentReference[] = [
  { kind: "delegation.spawn", provider_session_id: "a", session_id: null },
  { kind: "delegation.spawn", provider_session_id: "agent-b", session_id: null, metadata: { role: "Check dependencies" } },
  { kind: "delegation.spawn", provider_session_id: "b", session_id: null },
  { kind: "delegation.metadata", provider_session_id: "c", session_id: null },
];

describe("subagent roster", () => {
  it("never routes a shared swarm tool call to the last member", () => {
    const map = buildSubagentTaskMap([worker("a"), worker("b", { parent_tool_call_id: "call-a" })], []);
    expect(map.get("tool:call-a")).toBeUndefined();
    expect(map.get("agent-a")).toBe("a");
  });

  it("deduplicates exact native references and keeps missing transcripts distinct from live agents", () => {
    const rows = subagentRoster([worker("a", { finished: false })], references, null, Date.now());
    expect(rows.map(w => [w.title, w.status])).toEqual([
      ["Worker a", "unknown"], ["Check dependencies", "unknown"],
    ]);
    expect(rows[1].sessionId).toBeUndefined();
  });

  it("accepts a live task before ingest and removes the claim at expiry", () => {
    const delegation = {
      state: "pending" as const, count: 3, blocks_parent: true, valid_until: new Date(2000).toISOString(),
      items: [
        { id: "a", kind: "agent", status: "waiting" },
        { id: "b", kind: "subagent", status: "running", description: "Resolve dependencies" },
        { id: "command", kind: "shell", status: "running" },
      ],
    };
    expect(followWorkers(delegation, 1999)).toBe(true);
    expect(followWorkers(delegation, 2000)).toBe(false);
    expect(followWorkers({ ...delegation, items: [delegation.items[2]] }, 1999)).toBe(false);
    const workers = [worker("a", { ended_at: new Date(500).toISOString() })];
    const rows = subagentRoster(workers, references, delegation, 1999);
    expect(rows.map(w => [w.title, w.status])).toEqual([
      ["Resolve dependencies", "running"], ["Worker a", "waiting"],
    ]);
    expect(subagentRoster(workers, references, delegation, 2000).map(w => w.status)).toEqual(["unknown", "unknown"]);
  });

  it("keeps exact OMP outcomes when the live registry expires and ignores stale progress", () => {
    const children = [worker("a", { provider: "omp" }), worker("nested", { parent_session_id: "a" })];
    const rows = subagentRoster(children, references, {
      state: "pending", count: 1, blocks_parent: true, valid_until: new Date(1000).toISOString(),
      items: [{ id: "a", session_id: "a", kind: "agent", status: "running" }],
      recent_items: [
        { id: "job", session_id: "a", kind: "agent", status: "failed", native_progress: { status: "running" } },
        { id: "unloaded", session_id: "remote", kind: "subagent", status: "completed" },
        { id: "b", kind: "agent", status: "stopped" },
        { id: "nested", kind: "agent", status: "failed" },
        { id: "unlinked", kind: "agent", status: "failed" },
        { id: "other", session_id: "nested", kind: "shell", status: "failed" },
      ],
    }, 2000, "parent");
    expect(rows).toHaveLength(4);
    expect(rows.find(row => row.sessionId === "remote")?.status).toBe("done");
    expect(rows.find(row => row.title === "Check dependencies")?.status).toBe("cancelled");
    expect(withWorkerStatuses(children, rows).map(subagentLiveTone)).toEqual(["failed", "unknown"]);
  });

  it("keeps queued workers active and agrees with inline counts", () => {
    const children = [worker("a"), worker("b")];
    const rows = subagentRoster(children, [], {
      state: "pending", count: 2, blocks_parent: true, valid_until: "2099-01-01T00:00:00Z",
      items: [
        { id: "a", kind: "agent", status: "queued", native_progress: { status: "running" } },
        { id: "b", kind: "agent", status: "running" },
      ],
    }, Date.now());
    expect(rows.filter(isActiveWorker)).toHaveLength(2);
    expect(rows.map(w => w.status)).toEqual(["queued", "running"]);
    const inline = withWorkerStatuses(children, rows);
    expect(inline.map(subagentLiveTone)).toEqual(["queued", "running"]);
    expect(summarizeSubagents(inline)).toBe("2 agents · 1 running, 1 queued");
  });

  it("requires evidence of a later run to reopen a completed agent", () => {
    const children = [worker("a", {
      finished: true, last_activity_at: new Date(6000).toISOString(),
      metadata: { finished_at: new Date(1000).toISOString() },
    })];
    const at = (ms: number) => subagentRoster(children, [], {
      state: "pending", count: 1, blocks_parent: true, valid_until: "2099-01-01T00:00:00Z",
      items: [{ id: "a", kind: "agent", status: "running", native_progress: { observed_at: new Date(ms).toISOString() } }],
    }, Date.now());
    expect(at(6000)[0].status).toBe("done");
    expect(at(6001)[0].status).toBe("running");
    expect(withWorkerStatuses(children, at(6001))[0]).toMatchObject({ finished: false, live_status: "running" });
  });

  it("does not let an old task result close a later child", () => {
    const rows = subagentRoster([worker("a", { last_activity_at: new Date(9000).toISOString(), live_status: "running" })], [], {
      state: "none", count: 0, blocks_parent: false,
      recent_items: [{ id: "a", kind: "agent", status: "failed", ended_at: new Date(1000).toISOString() }],
    }, Date.now());
    expect(rows[0].status).toBe("running");
  });

  it("does not assign one live claim to two workers sharing an alias", () => {
    const rows = subagentRoster([worker("a"), worker("b", { provider_session_id: "a" })], [], {
      state: "pending", count: 1, blocks_parent: true, valid_until: "2099-01-01T00:00:00Z",
      items: [{ id: "a", kind: "agent", status: "running" }],
    }, Date.now());
    expect(rows.filter(row => row.status === "running").map(row => row.sessionId)).toEqual([undefined]);
  });

  it("keeps cancelled distinct from completed and shows a blocked assignment before ingest", () => {
    const rows = subagentRoster([worker("a", { finished: true, live_status: "cancelled" })], [], {
      state: "pending", count: 1, blocks_parent: true, valid_until: "2099-01-01T00:00:00Z",
      items: [{ id: "b", kind: "agent", status: "blocked" }],
    }, Date.now());
    expect(rows.map(w => w.status)).toEqual(["blocked", "cancelled"]);
  });

  it("keeps terminal child evidence, nested depth and Hatch attribution", () => {
    const rows = subagentRoster([
      worker("a", { finished: true, metadata: { origin_kind: "hatch_automation" } }),
      worker("b", { parent_session_id: "a", live_status: "failed", finished: true }),
    ], [], {
      state: "pending", count: 1, blocks_parent: true, valid_until: "2099-01-01T00:00:00Z",
      items: [{ id: "a", session_id: "a", kind: "agent", status: "running" }],
    }, Date.now());
    expect(rows[0]).toMatchObject({ status: "done", hatch: true, depth: 0 });
    expect(rows[1]).toMatchObject({ status: "failed", depth: 1 });
  });
});

function Fixture({ children }: { children: SessionSubagent[] }) {
  const { show, panel, toggle } = useSubagentPanel("parent", subagentRoster(children, [], null, Date.now()), false);
  return (
    <TestRouter>
      <OpenSubagents.Provider value={show}>
        {toggle}<InlineAgents ids={["a"]} />{panel}
      </OpenSubagents.Provider>
    </TestRouter>
  );
}

const running = [worker("a", { live_status: "running" }), worker("b", { live_status: "waiting" })];
const finished = running.map(w => ({ ...w, finished: true, live_status: null }));

describe("subagent panel", () => {
  afterEach(() => vi.unstubAllGlobals());
  it("counts only active work and keeps history accessible after the last worker finishes", () => {
    vi.stubGlobal("matchMedia", () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    const history = Array.from({ length: 46 }, (_, i) => worker(String(i), { finished: i < 33 ? true : null }));
    const { rerender } = render(<Fixture>{[...history, running[0]]}</Fixture>);
    const toggle = screen.getByRole("button", { name: "Subagents, 1 active" });
    expect(toggle).toHaveTextContent("1 active agent");
    fireEvent.click(toggle);
    expect(document.querySelector(".subagent-summary")).toHaveTextContent(/^1 running$/);
    expect(document.querySelector("details")).toHaveAttribute("data-worker", "a");
    expect(screen.getByRole("heading", { name: "History" })).toBeVisible();
    fireEvent.click(screen.getByText("Worker a"));
    rerender(<Fixture>{[...history, finished[0]]}</Fixture>);
    expect(document.querySelector("details[open] a")).toHaveAttribute("href", "/timeline/a");
    expect(screen.queryByRole("button", { name: /Subagents/ })).toBeNull();
    expect(document.querySelectorAll("details")).toHaveLength(47);
    fireEvent.click(screen.getByText("Back to chat"));
    fireEvent.click(screen.getByText("1 agent"));
    expect(document.querySelector("details[open] a")).toHaveAttribute("href", "/timeline/a");
  });

  it("identifies the parent when a nested worker is still active after its parent finishes", () => {
    vi.stubGlobal("matchMedia", () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    render(<Fixture>{[finished[0], { ...running[1], parent_session_id: "a" }]}</Fixture>);
    fireEvent.click(screen.getByRole("button", { name: "Subagents, 1 active" }));
    expect(document.querySelector("details")).toHaveTextContent("From Worker a");
    expect(screen.getByText("Worker a")).toBeVisible();
  });

  it("opens automatically for concurrent workers on desktop and respects dismissal through updates", () => {
    vi.stubGlobal("matchMedia", () => ({ matches: true, addEventListener() {}, removeEventListener() {} }));
    const { rerender } = render(<Fixture>{running}</Fixture>);
    expect(screen.getByRole("complementary")).toHaveTextContent("1 running · 1 waiting");
    rerender(<Fixture>{finished}</Fixture>);
    expect(screen.getByRole("complementary")).toHaveTextContent("2 done");
    fireEvent.click(screen.getByText("Hide ×"));
    rerender(<Fixture>{running}</Fixture>);
    expect(screen.queryByRole("complementary")).toBeNull();
    fireEvent.click(screen.getByText("1 agent"));
    expect(document.querySelector("details[open] a")).toHaveAttribute("href", "/timeline/a");
  });

  it("keeps the phone conversation visible until the reader opens the dialog", () => {
    vi.stubGlobal("matchMedia", () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    render(<Fixture>{running}</Fixture>);
    expect(screen.queryByRole("dialog")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /Subagents/ }));
    expect(screen.getByRole("dialog")).toHaveTextContent("Worker a");
    fireEvent.click(screen.getByText("Back to chat"));
    expect(screen.queryByRole("dialog")).toBeNull();
  });
});
