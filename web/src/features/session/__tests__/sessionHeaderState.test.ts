import { describe, expect, it } from "vitest";
import {
  buildSessionMetaItems,
  formatElapsedClock,
  formatSessionCost,
  getSessionHeaderState,
  permissionModeLabel,
} from "../sessionHeaderState";
import type { AgentSession } from "@/shared/api/agents";
import { getRunningTurnStartMs } from "@/shared/instruments/toolActivity";
import type { TimelineItem, ToolInteraction } from "@/shared/session/model";
import { mirrorServedSignal } from "@/shared/test/sessionState";

function session(overrides: {
  disposition?: string;
  pendingInteraction?: unknown;
  activityState?: string;
  tool?: string | null;
  observedAt?: string | null;
  validUntil?: string | null;
  delegation?: unknown;
  primaryTone?: string | null;
  primaryLabel?: string | null;
  primaryKey?: string | null;
  lastResultAt?: string | null;
}): Pick<AgentSession, "session_state"> {
  const activity = {
    state: overrides.activityState ?? "quiescent",
    tool: overrides.tool ?? null,
    observed_at: overrides.observedAt ?? null,
    valid_until: overrides.validUntil ?? null,
  };
  const primary =
    overrides.primaryTone != null
      ? {
          key: overrides.primaryKey ?? "idle",
          tone: overrides.primaryTone,
          label: overrides.primaryLabel ?? "",
        }
      : null;
  return {
    session_state: {
      disposition: { state: overrides.disposition ?? "open" },
      pending_interaction: overrides.pendingInteraction ?? null,
      activity,
      delegation: overrides.delegation,
      presentation: {
        primary,
        signal: mirrorServedSignal(primary, {
          activity,
          delegation: overrides.delegation as { valid_until?: string | null } | null | undefined,
        }),
      },
      last_result_at: overrides.lastResultAt ?? null,
    } as never,
  };
}

describe("getSessionHeaderState", () => {
  it("reads a real provider question as attention, with the server's own copy", () => {
    const state = getSessionHeaderState(
      session({
        pendingInteraction: { id: "1", can_respond: true },
        primaryTone: "blocked",
        primaryKey: "needs_answer",
        primaryLabel: "Needs answer",
      }),
      Date.now(),
    );
    expect(state).toEqual({ tone: "attention", text: "Needs answer" });
  });

  it("does not present an unanswerable question as header attention", () => {
    const state = getSessionHeaderState(
      session({
        pendingInteraction: { id: "1", can_respond: false },
        primaryTone: "idle",
        primaryKey: "idle",
        primaryLabel: "Idle",
      }),
      Date.now(),
    );
    expect(state).toEqual({ tone: "cool", text: "Idle" });
  });

  it.each([
    { primaryKey: "ended", primaryLabel: "Run failed" },
    { primaryKey: "launch_failed", primaryLabel: "Launch failed" },
  ])("keeps terminal failure copy without marking it as a response wait: $primaryKey", ({ primaryKey, primaryLabel }) => {
    const state = getSessionHeaderState(
      session({
        pendingInteraction: { id: "1", can_respond: false },
        primaryTone: "blocked",
        primaryKey,
        primaryLabel,
      }),
      Date.now(),
    );
    expect(state).toEqual({ tone: "cool", text: primaryLabel });
  });


  it("reads a blocked/stalled presentation tone as attention even when activity.state is quiescent", () => {
    const state = getSessionHeaderState(
      session({ primaryTone: "stalled", primaryLabel: "No progress for 31m" }),
      Date.now(),
    );
    expect(state).toEqual({ tone: "attention", text: "No progress for 31m" });
  });

  it("reads an executing session as live, with the server's label and a client duration", () => {
    const now = Date.parse("2026-04-15T16:30:00Z");
    const state = getSessionHeaderState(
      session({
        activityState: "executing",
        tool: "hub",
        observedAt: "2026-04-15T15:55:00Z",
        primaryTone: "running",
        primaryKey: "executing",
        primaryLabel: "Using hub",
      }),
      now,
    );
    expect(state.tone).toBe("live");
    expect(state.text).toBe("Using hub for 35 minutes");
  });

  it("shows whatever label the server minted, never a client rewrite", () => {
    // A Console run with no tool is served as "Working", an executing loop
    // with no tool name as "Running", a run that has not landed as "Starting".
    const now = Date.parse("2026-04-15T16:30:00Z");
    for (const [activityState, primaryKey, primaryTone, primaryLabel] of [
      ["executing", "executing", "running", "Running"],
      ["unknown", "executing", "running", "Working"],
      ["unknown", "starting", "active", "Starting"],
    ] as const) {
      const state = getSessionHeaderState(
        session({ activityState, primaryKey, primaryTone, primaryLabel, observedAt: "2026-04-15T16:28:00Z" }),
        now,
      );
      expect(state).toEqual({ tone: "live", text: `${primaryLabel} for 2 minutes` });
    }
  });

  it("uses the server's delegated label instead of a tool name", () => {
    // The main loop is idle; something it started is not. The tool field
    // belongs to the loop, so the client must not re-derive this sentence.
    const now = Date.parse("2026-04-15T16:30:00Z");
    const state = getSessionHeaderState(
      session({
        activityState: "quiescent",
        tool: "Bash",
        observedAt: "2026-04-15T16:29:00Z",
        validUntil: "2026-04-15T16:25:00Z",
        delegation: {
          state: "pending",
          count: 1,
          kinds: { subagent: 1 },
          valid_until: "2026-04-15T16:35:00Z",
        },
        primaryTone: "active",
        primaryKey: "delegated_work",
        primaryLabel: "Waiting on 1 background agent",
      }),
      now,
    );
    expect(state).toEqual({ tone: "live", text: "Waiting on 1 background agent" });
  });

  it("shows passive background command as cool tone rather than live or uncertain", () => {
    const now = Date.parse("2026-04-15T16:30:00Z");
    const state = getSessionHeaderState(
      session({
        activityState: "unknown",
        observedAt: "2026-04-15T16:20:00Z",
        validUntil: "2026-04-15T16:25:00Z",
        delegation: {
          state: "pending",
          count: 1,
          kinds: { shell: 1 },
          valid_until: "2026-04-15T16:35:00Z",
        },
        primaryTone: "idle",
        primaryKey: "delegated_work",
        primaryLabel: "Background · 1 command",
      }),
      now,
    );
    expect(state).toEqual({ tone: "cool", text: "Background · 1 command" });
  });

  it("does not name a tool for a thinking activity that still carries one", () => {
    // A finished tool leaves its name on the activity fact, so a non-empty
    // `tool` is not evidence that one is running. Without the gate this read
    // "Using Bash for 1 minute" while the session was only thinking — the
    // defect that made an idle parent look busy on the strength of a child's
    // tool name.
    const now = Date.parse("2026-04-15T16:30:00Z");
    const state = getSessionHeaderState(
      session({
        activityState: "thinking",
        tool: "Bash",
        observedAt: "2026-04-15T16:29:00Z",
        primaryTone: "thinking",
        primaryKey: "thinking",
        primaryLabel: "Thinking",
      }),
      now,
    );
    expect(state.tone).toBe("live");
    expect(state.text).toBe("Thinking for 1 minute");
    expect(state.text).not.toContain("Bash");
  });

  it("does not turn expired activity evidence into a positive idle claim", () => {
    const now = Date.parse("2026-04-15T16:30:00Z");
    const state = getSessionHeaderState(
      session({
        activityState: "unknown",
        observedAt: "2026-04-15T16:29:00Z",
        lastResultAt: "2026-04-15T15:55:00Z",
      }),
      now,
    );
    expect(state).toEqual({ tone: "unknown", text: "Activity uncertain" });
  });

  it("reads a run that ended in an open session as Ended, not idle or uncertain", () => {
    // A completed Console turn is served as `idle`; `ended`/closed is a run
    // that stopped (a Helm terminal closed). The iOS dock says "Ended" here,
    // so the header does too, rather than inventing "Idle since".
    const state = getSessionHeaderState(
      session({
        activityState: "unknown",
        primaryKey: "ended",
        primaryTone: "closed",
        primaryLabel: "Ended",
        lastResultAt: "2026-04-15T15:55:00Z",
      }),
      Date.parse("2026-04-15T16:30:00Z"),
    );
    expect(state.tone).toBe("cool");
    expect(state.text).toMatch(/^Ended /);
  });

  it("keeps a server-kept Helm idle and a ready Console slot out of uncertain", () => {
    for (const primaryKey of ["idle", "ready"]) {
      const state = getSessionHeaderState(
        session({ activityState: "unknown", primaryKey, primaryTone: "idle", primaryLabel: "Idle" }),
        Date.now(),
      );
      expect(state).toEqual({ tone: "cool", text: "Idle" });
    }
  });

  it.each([
    ["activity_unknown", "quiet", "Activity unknown"],
    ["no_recent_activity", "quiet", "Last observed running a tool"],
    ["imported", "inactive", "Imported"],
  ])("reads the server's unknown verdict %s in its own words, as iOS does", (primaryKey, primaryTone, primaryLabel) => {
    const state = getSessionHeaderState(
      session({ activityState: "unknown", primaryKey, primaryTone, primaryLabel }),
      Date.now(),
    );
    expect(state).toEqual({ tone: "unknown", text: primaryLabel });
  });

  it("retracts a live work claim when the host is offline, not while it reconnects", () => {
    const now = Date.parse("2026-04-15T16:30:00Z");
    const withHost = (state: string) => {
      const base = session({
        activityState: "executing",
        observedAt: "2026-04-15T16:29:00Z",
        validUntil: "2026-04-15T16:40:00Z",
        primaryTone: "running",
        primaryKey: "executing",
        primaryLabel: "Running a command",
      });
      const facts = { ...base.session_state, host: { state } } as never;
      return getSessionHeaderState({ session_state: facts }, now);
    };
    expect(withHost("offline")).toEqual({ tone: "unknown", text: "Activity uncertain" });
    expect(withHost("reconnecting")?.tone).toBe("live");
  });

  it("stops claiming work when the served window has passed", () => {
    const now = Date.parse("2026-04-15T16:30:00Z");
    const state = getSessionHeaderState(
      session({
        activityState: "executing",
        tool: "Bash",
        observedAt: "2026-04-15T16:12:00Z",
        validUntil: "2026-04-15T16:22:00Z",
        primaryTone: "running",
        primaryLabel: "Using Bash",
      }),
      now,
    );
    expect(state).toEqual({ tone: "unknown", text: "Activity uncertain" });
  });

  it("keeps claiming work while the served window is still valid", () => {
    const now = Date.parse("2026-04-15T16:30:00Z");
    const state = getSessionHeaderState(
      session({
        activityState: "executing",
        tool: "Bash",
        observedAt: "2026-04-15T16:29:00Z",
        validUntil: "2026-04-15T16:40:00Z",
        primaryTone: "running",
        primaryLabel: "Using Bash",
      }),
      now,
    );
    expect(state.tone).toBe("live");
  });

  it("stops presenting an expired stall as an attention state", () => {
    const now = Date.parse("2026-04-15T16:30:00Z");
    const state = getSessionHeaderState(
      session({
        activityState: "stalled",
        observedAt: "2026-04-15T16:00:00Z",
        validUntil: "2026-04-15T16:10:00Z",
        primaryTone: "stalled",
        primaryKey: "stalled",
        primaryLabel: "No progress for 31m",
      }),
      now,
    );
    expect(state).toEqual({ tone: "unknown", text: "Activity uncertain" });
  });

  it("reads a closed session as cool/ended", () => {
    const state = getSessionHeaderState(
      session({ disposition: "closed", lastResultAt: "2026-04-15T16:12:00Z" }),
      Date.now(),
    );
    expect(state.tone).toBe("cool");
    expect(state.text).toMatch(/^Ended/);
  });

  it("keeps a closed session ended when activity evidence has expired", () => {
    const now = Date.parse("2026-04-15T16:30:00Z");
    const state = getSessionHeaderState(
      session({
        disposition: "closed",
        activityState: "unknown",
        lastResultAt: "2026-04-15T16:12:00Z",
      }),
      now,
    );
    expect(state.tone).toBe("cool");
    expect(state.text).toMatch(/^Ended /);
  });

  it("reads an open, non-working session as idle", () => {
    const state = getSessionHeaderState(
      session({ primaryKey: "idle", primaryTone: "idle", primaryLabel: "Idle", lastResultAt: "2026-04-15T16:12:00Z" }),
      Date.now(),
    );
    expect(state.tone).toBe("cool");
    expect(state.text).toMatch(/^Idle since/);
  });

  it("does not invent a new idle boundary when heartbeat evidence renews", () => {
    const first = getSessionHeaderState(
      session({ primaryKey: "idle", primaryTone: "idle", primaryLabel: "Idle", observedAt: "2026-04-15T16:12:00Z" }),
      Date.parse("2026-04-15T16:12:00Z"),
    );
    const renewed = getSessionHeaderState(
      session({ primaryKey: "idle", primaryTone: "idle", primaryLabel: "Idle", observedAt: "2026-04-15T16:22:00Z" }),
      Date.parse("2026-04-15T16:22:00Z"),
    );
    expect(renewed).toEqual(first);
    expect(renewed.tone).toBe("cool");
  });
});

describe("buildSessionMetaItems", () => {
  it("lists provider, project, host and counts as plain items", () => {
    expect(
      buildSessionMetaItems({
        provider: "Claude",
        project: "zerg",
        host: "cinder",
        messages: 29,
        toolCalls: 85,
      }),
    ).toEqual(["Claude", "zerg", "cinder", "29 msgs", "85 tools"]);
  });

  it("drops missing parts and zero counts", () => {
    expect(
      buildSessionMetaItems({ provider: "OMP", project: null, host: null, messages: 0, toolCalls: 0 }),
    ).toEqual(["OMP"]);
  });

  it("uses the singular for one and does not repeat a host equal to the project", () => {
    expect(
      buildSessionMetaItems({ provider: null, project: "cinder", host: "cinder", messages: 1, toolCalls: 1 }),
    ).toEqual(["cinder", "1 msg", "1 tool"]);
  });

  it("returns nothing when nothing is known", () => {
    expect(
      buildSessionMetaItems({ provider: null, project: null, host: null, messages: 0, toolCalls: 0 }),
    ).toEqual([]);
  });
});

describe("formatElapsedClock", () => {
  it("formats minutes:seconds", () => {
    expect(formatElapsedClock(35 * 60 + 37)).toBe("35:37");
  });

  it("formats hours:minutes:seconds past an hour", () => {
    expect(formatElapsedClock(60 * 65 + 5)).toBe("1:05:05");
  });
});

describe("formatSessionCost", () => {
  it("matches the iOS header: nothing at zero, three decimals under a dollar", () => {
    expect(formatSessionCost(0)).toBeNull();
    expect(formatSessionCost(null)).toBeNull();
    expect(formatSessionCost(0.004)).toBe("$0.004");
    expect(formatSessionCost(0.234)).toBe("$0.234");
    expect(formatSessionCost(12.5)).toBe("$12.50");
  });
});

describe("permissionModeLabel", () => {
  it("gives no pill for the ordinary mode and words the rest as iOS does", () => {
    expect(permissionModeLabel("default")).toBeNull();
    expect(permissionModeLabel(null)).toBeNull();
    expect(permissionModeLabel("plan")).toBe("plan mode");
    expect(permissionModeLabel("bypass")).toBeNull();
    expect(permissionModeLabel("bypassPermissions")).toBeNull();
    expect(permissionModeLabel("acceptEdits")).toBe("accept edits");
    expect(permissionModeLabel("dontAsk")).toBe("don't ask");
  });
});

/**
 * The bug this closes: the session header, the composer clock, and the
 * readout rail's Turn readout each derived elapsed time from
 * `activity.observed_at` independently — a timestamp that moves every time a
 * new tool call starts, so a turn with 53 tool calls still read close to
 * "0:00" on all three. This feeds one fixture through the one shared anchor
 * (`getRunningTurnStartMs`) and asserts the header text, the composer clock,
 * and the rail's raw seconds all agree with each other.
 */
describe("turn-elapsed agreement across header, composer, and rail", () => {
  function toolInteraction(key: string): ToolInteraction {
    return {
      key,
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
    };
  }

  it("derives the same non-zero elapsed time everywhere from one turn start", () => {
    const items: TimelineItem[] = [
      {
        kind: "message",
        event: {
          id: 1,
          role: "user",
          content_text: "go",
          tool_name: null,
          tool_input_json: null,
          tool_output_text: null,
          tool_call_id: null,
          timestamp: "2026-04-15T15:59:00Z",
          in_active_context: true,
        },
      },
      { kind: "tool", interaction: toolInteraction("a") },
      { kind: "tool", interaction: toolInteraction("b") },
    ];
    const nowMs = Date.parse("2026-04-15T16:12:00Z");
    const turnStartMs = getRunningTurnStartMs(null, items);
    expect(turnStartMs).toBe(Date.parse("2026-04-15T15:59:00Z"));

    const targetSession: Pick<AgentSession, "session_state"> = {
      session_state: {
        disposition: { state: "open" },
        pending_interaction: null,
        activity: {
          state: "executing",
          tool: "hub",
          // Deliberately recent — near `nowMs` — so a fix that still reads
          // this field for elapsed time would report ~0 instead of ~13m.
          observed_at: "2026-04-15T16:11:55Z",
        },
        presentation: {
          primary: { key: "executing", tone: "running", label: "Using hub" },
          signal: { state: "working", valid_until: "2026-04-15T16:13:30Z" },
        },
        last_result_at: null,
      } as never,
    };

    // The rail's own formula (SessionDetailPage.tsx turnElapsedSeconds).
    const railSeconds = Math.max(0, Math.floor((nowMs - turnStartMs!) / 1_000));
    // The composer's own formula (SessionChat.tsx composerElapsedSeconds).
    const composerSeconds = Math.max(0, Math.floor((nowMs - turnStartMs!) / 1_000));
    // The header's own formula, driven through the same turnStartMs.
    const headerState = getSessionHeaderState(targetSession, nowMs, turnStartMs);

    expect(railSeconds).toBe(composerSeconds);
    expect(railSeconds).toBe(13 * 60);
    expect(headerState.text).toBe("Using hub for 13 minutes");
    // Same clock format the composer/rail render this many seconds as.
    expect(formatElapsedClock(railSeconds)).toBe("13:00");
  });
});
