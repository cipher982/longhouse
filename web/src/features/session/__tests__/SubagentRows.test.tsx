import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { TestRouter } from "@/shared/test/test-utils";
import type { SessionSubagent, SubagentReference } from "@/shared/api/agents";
import { AgentRows, LaunchedAgents } from "../SubagentRows";
import { buildSubagentTaskMap } from "../timeline/timelineHelpers";
import { subagentLiveTone, summarizeSubagents } from "@/shared/session/model/subagents";
import { followWorkers, idsOfThoseBack, inLaunchOrder, isActiveWorker, pickRows, subagentRoster, waitWords, withWorkerStatuses, workBesideAgents, type Worker } from "../subagentRoster";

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

  it("keeps terminal child evidence and nested depth", () => {
    const rows = subagentRoster([
      worker("a", { finished: true, metadata: { origin_kind: "hatch_automation" } }),
      worker("b", { parent_session_id: "a", live_status: "failed", finished: true }),
    ], [], {
      state: "pending", count: 1, blocks_parent: true, valid_until: "2099-01-01T00:00:00Z",
      items: [{ id: "a", session_id: "a", kind: "agent", status: "running" }],
    }, Date.now());
    expect(rows[0]).toMatchObject({ status: "done", depth: 0 });
    expect(rows[1]).toMatchObject({ status: "failed", depth: 1 });
  });
});

describe("workBesideAgents", () => {
  const until = new Date(2_000).toISOString();
  const agent = { id: "agent-a", kind: "subagent", status: "running" };
  const command = { id: "sh", kind: "shell", status: "running", description: "Run tests" };
  const registry = (items: Array<Record<string, unknown>>, count = items.length) =>
    ({ state: "pending", count, blocks_parent: true, valid_until: until, summary: "served", items }) as unknown as Parameters<typeof workBesideAgents>[0];

  it("is nothing when only agents run, and the rest when something else does", () => {
    expect(workBesideAgents(registry([agent]), 1_999)).toBeUndefined();
    expect(workBesideAgents(registry([agent, command]), 1_999)).toMatchObject({ count: 1, items: [command], summary: null });
  });

  it("keeps everything the live line does not show", () => {
    // A command an agent runs, and an agent nobody can place.
    const owned = { ...command, parent_agent_id: "a" };
    const vague = { id: "v", kind: "agent", status: "on it" };
    expect(workBesideAgents(registry([agent, owned, vague]), 1_999)).toMatchObject({ count: 2, items: [owned, vague], kinds: { shell: 1, agent: 1 } });
    // No agent at work: the line lists none, so nothing is taken away.
    const over = registry([{ ...agent, status: "completed" }, owned]);
    expect(workBesideAgents(over, 1_999)).toBe(over);
    // The provider's own plumbing is not the reader's.
    expect(workBesideAgents(registry([agent, { ...command, internal: true }]), 1_999)).toBeUndefined();
  });

  it("leaves alone what the transcript cannot list: no agents, an expired report, more than it names", () => {
    const commands = registry([command]);
    expect(workBesideAgents(commands, 1_999)).toBe(commands);
    const expired = registry([agent]);
    expect(workBesideAgents(expired, 2_000)).toBe(expired);
    expect(workBesideAgents(registry([agent], 3), 1_999)).toMatchObject({ count: 2, items: [] });
  });
});

const row = (key: string, over: Partial<Worker> = {}): Worker => ({ key, sessionId: key, title: `Worker ${key}`, depth: 0, status: "running", ...over });

describe("rows of a fan-out", () => {
  it("lists agents oldest first, each with the ones it started under it", () => {
    const at = (second: number) => new Date(second * 1_000).toISOString();
    const rows = [row("new", { startedAt: at(30) }), row("its-own", { startedAt: at(40), depth: 1 }), row("old", { startedAt: at(10) }), row("no-start")];
    expect(inLaunchOrder(rows).map((r) => r.key)).toEqual(["old", "new", "its-own", "no-start"]);
    // Started at one moment, they stay in the order they were launched.
    expect(inLaunchOrder([row("a", { startedAt: at(5) }), row("b", { startedAt: at(5) })]).map((r) => r.key)).toEqual(["a", "b"]);
  });

  it("keeps a row in its place while its agent works, and gives it to the next one when it is back", () => {
    const all = ["a", "b", "c", "d"].map((key) => row(key));
    expect(pickRows([], all, 2)).toEqual(["a", "b"]);
    const aIsBack = all.map((r) => (r.key === "a" ? { ...r, status: "done" as const } : r));
    expect(pickRows(["a", "b"], aIsBack, 2)).toEqual(["c", "b"]);
    // No one left to take it: it stays, and says it is back.
    expect(pickRows(["a", "b"], aIsBack.slice(0, 2), 2)).toEqual(["a", "b"]);
    expect(pickRows(["a", "b"], aIsBack.slice(1), 2)).toEqual(["b", "c"]);
  });

  it("names what an agent waits on", () => {
    expect(waitWords({ shell: 1 })).toBe("waiting on a command");
    expect(waitWords({ timer: 1 })).toBe("waiting on a timer");
    expect(waitWords({ shell: 3 })).toBe("waiting on 3 commands");
    expect(waitWords({ shell: 1, timer: 1 })).toBe("waiting on 2 tasks");
    expect(waitWords({})).toBeNull();
  });

  it("keeps one key from the assignment to the transcript, and knows who is back by either id", () => {
    const delegation = {
      state: "pending" as const, count: 1, blocks_parent: true, valid_until: "2099-01-01T00:00:00Z",
      items: [{ id: "agent-a", kind: "agent", status: "running" }],
    };
    const [before] = subagentRoster([], [], delegation, Date.now(), "parent");
    const [after] = subagentRoster([worker("session-a", { provider_session_id: "agent-a", parent_session_id: "parent", finished: true })], [], { ...delegation, items: [] }, Date.now(), "parent");
    expect(after.key).toBe(before.key);
    expect([...idsOfThoseBack([after])]).toEqual(["session-a", "a"]);
  });
});

describe("agent rows", () => {
  it("says what each agent is, what it does and how long it has run, and opens its transcript", () => {
    const startedAt = new Date(Date.now() - 125_000).toISOString();
    render(<TestRouter><AgentRows label="Agents" workers={[
      row("a", { step: "Reading parser.rs", startedAt }),
      row("b", { status: "waiting", step: "Waiting for the bench" }),
      row("c", { status: "queued", sessionId: null }),
    ]} /></TestRouter>);
    const [a, b, c] = screen.getAllByTestId("subagent-row");
    expect(a).toHaveTextContent(/^Worker arunningReading parser\.rs2:0\d$/);
    expect(a.querySelector("a")).toHaveAttribute("href", "/timeline/a");
    expect(b).toHaveTextContent(/^Worker bwaitingWaiting for the bench$/);
    expect(c).toHaveTextContent(/^Worker cqueued$/);
    expect(c.querySelector("a")).toBeNull();
  });

  it("shows no clock for an old start, and how long a finished one took", () => {
    render(<TestRouter><AgentRows label="Agents" workers={[
      row("b", { startedAt: new Date(Date.now() - 3 * 86_400_000).toISOString() }),
      row("c", { status: "done", durationMs: 125_000 }),
    ]} /></TestRouter>);
    const [b, c] = screen.getAllByTestId("subagent-row");
    expect(b).toHaveTextContent(/^Worker brunning$/);
    expect(c).toHaveTextContent(/^Worker cdone2m 5s$/);
  });

  it("holds a wide fan-out to a few rows until asked", () => {
    render(<TestRouter><AgentRows label="Agents" workers={Array.from({ length: 22 }, (_, i) => row(String(i)))} /></TestRouter>);
    expect(screen.getAllByTestId("subagent-row")).toHaveLength(6);
    fireEvent.click(screen.getByRole("button", { name: "16 more" }));
    expect(screen.getAllByTestId("subagent-row")).toHaveLength(22);
  });
});

describe("launched agents", () => {
  it("names the agents a call started, not the ones those started, and says which failed", () => {
    const onShowAll = vi.fn();
    render(<TestRouter><LaunchedAgents summary="Started 5 agents" onShowAll={onShowAll} agents={[
      worker("a"), worker("nested", { parent_session_id: "a" }), worker("b", { live_status: "failed" }), worker("c"), worker("d"), worker("e"),
    ]} /></TestRouter>);
    expect(screen.getByTestId("launched-subagents")).toHaveTextContent(/^Worker aWorker b failedWorker c2 more$/);
    fireEvent.click(screen.getByRole("button", { name: "2 more" }));
    expect(onShowAll).toHaveBeenCalled();
  });

  it("does not repeat a name the row already says", () => {
    render(<TestRouter><LaunchedAgents summary="Agent Worker a" onShowAll={() => {}} agents={[worker("a")]} /></TestRouter>);
    expect(screen.getByRole("link", { name: "Open transcript: Worker a" })).toHaveAttribute("href", "/timeline/a");
  });
});
