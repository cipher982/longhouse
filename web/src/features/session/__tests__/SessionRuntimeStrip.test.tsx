import { describe, expect, it } from "vitest";
import type { AgentSession } from "@/shared/api/agents";
import { makeSessionStateFacts, mirrorServedSignal } from "@/shared/test/sessionState";

import {
  advanceProviderEvidenceTransition,
  buildSessionLedgerState,
  providerEvidenceIdentity,
  withObservationAge,
} from "../SessionRuntimeStrip";

type Transition = Parameters<typeof advanceProviderEvidenceTransition>[1];

function evidence(observedAt = "2026-09-09T19:00:00.000Z") {
  return providerEvidenceIdentity({
    observed_at: observedAt,
    state: "executing",
    tool: "Read",
    source: "provider",
  });
}

function working(overrides: Partial<Transition> = {}): Transition {
  return {
    sessionId: "session-1",
    tone: "working",
    resultAt: null,
    streamConnected: true,
    providerEvidenceIdentity: evidence(),
    preInterruptionEvidenceIdentity: null,
    hadObservedWork: true,
    interrupted: false,
    ...overrides,
  };
}

function session(
  id: string,
  options: Parameters<typeof makeSessionStateFacts>[0] = {},
): AgentSession {
  return {
    id,
    session_state: makeSessionStateFacts(options),
    runtime_display: {} as AgentSession["runtime_display"],
  } as AgentSession;
}

const interaction = {
  mode: "managed_local" as const,
  isManagedLocalSession: true,
  capabilityLabel: "Live control",
};

describe("SessionRuntimeStrip connection presentation", () => {
  it("says what a waiting loop waits on, not the thinking its provider still reports", () => {
    // agy holds its prompt open while the model waits on backgrounded commands
    // and keeps reporting thinking; the server's label is the wait.
    const facts = makeSessionStateFacts({
      activity: "thinking",
      terminalAttached: true,
      observedAt: "2026-12-10T05:09:32.000Z",
      activityValidUntil: "2026-12-10T05:10:32.000Z",
    });
    const primary = { key: "delegated_work", label: "Waiting on 2 commands", tone: "active", observed_at: "2026-12-10T05:09:32.000Z" };
    const waiting = {
      id: "agy-wait",
      session_state: {
        ...facts,
        delegation: {
          state: "pending",
          count: 2,
          kinds: { shell: 2 },
          blocks_parent: true,
          valid_until: "2026-12-10T05:10:32.000Z",
          items: [],
        },
        presentation: { ...facts.presentation, primary },
      },
      runtime_display: {} as AgentSession["runtime_display"],
      transcript_preview: {
        tool_name: "run_command",
        tool_input_json: { command: "bun run raycast.ts" },
        is_stale: false,
      },
    } as unknown as AgentSession;

    const state = buildSessionLedgerState(waiting, interaction, Date.parse("2026-12-10T05:09:40.000Z"), true);

    expect(state.detail ?? "").not.toContain("bun run raycast.ts");
    const evidenceFact = state.facts.find((fact) => fact.label === "Provider evidence");
    expect(evidenceFact?.value).toContain("Waiting on 2 commands");
    expect(evidenceFact?.value).not.toContain("Thinking");
  });

  it("says the loop is compacting its context, not the call before it or Thinking", () => {
    // Claude's PreCompact: the activity axis stays thinking, the served label
    // says what the minute or two of silence is.
    const facts = makeSessionStateFacts({
      activity: "thinking",
      terminalAttached: true,
      observedAt: "2026-12-10T05:09:32.000Z",
      activityValidUntil: "2026-12-10T05:19:32.000Z",
    });
    const primary = {
      key: "compacting",
      label: "Compacting context",
      tone: "thinking",
      observed_at: "2026-12-10T05:09:32.000Z",
      main_label: "Compacting context",
    };
    const compacting = {
      id: "claude-compact",
      session_state: {
        ...facts,
        activity: { ...facts.activity, raw_kind: "compacting" },
        presentation: { ...facts.presentation, primary },
      },
      runtime_display: {} as AgentSession["runtime_display"],
      transcript_preview: {
        tool_name: "Bash",
        tool_input_json: { command: "cargo test --workspace" },
        is_stale: false,
      },
    } as unknown as AgentSession;

    const state = buildSessionLedgerState(compacting, interaction, Date.parse("2026-12-10T05:10:40.000Z"), true);

    expect(state.tone).toBe("working");
    expect(state.headline).toContain("Compacting context");
    expect(state.detail ?? "").not.toContain("cargo test");
    const evidenceFact = state.facts.find((fact) => fact.label === "Provider evidence");
    expect(evidenceFact?.value).toContain("Compacting context");
    expect(evidenceFact?.value).not.toContain("Thinking");
  });

  it("keeps the work claim during startup grace and reports the socket separately", () => {
    const state = buildSessionLedgerState(
      session("open-work", {
        activity: "executing",
        terminalAttached: true,
        observedAt: "2026-09-09T19:00:00.000Z",
        activityValidUntil: "2026-09-09T20:00:00.000Z",
      }),
      interaction,
      0,
      false,
      null,
      true,
    );

    // The grace is about the viewer's socket, never about the provider: a live
    // window keeps its claim, the connection line says "checking", and nothing
    // animates while no frame is arriving.
    expect(state.connection).toBe("checking");
    expect(state.tone).toBe("working");
    expect(state.animateWork).toBe(false);
  });

  it("keeps a still-valid work claim when the viewer is disconnected", () => {
    const state = buildSessionLedgerState(
      session("open-work", {
        activity: "executing",
        terminalAttached: true,
        observedAt: "2026-09-09T19:00:00.000Z",
        activityValidUntil: "2026-09-09T20:00:00.000Z",
      }),
      interaction,
      0,
      false,
    );

    expect(state.tone).toBe("working");
    expect(state.connection).toBe("reconnecting");
    expect(state.animateWork).toBe(false);
  });

  it("demotes a work claim whose window has passed", () => {
    const state = buildSessionLedgerState(
      session("open-work", {
        activity: "executing",
        terminalAttached: true,
        observedAt: "2026-09-09T19:00:00.000Z",
        activityValidUntil: "2026-09-09T19:30:00.000Z",
      }),
      interaction,
      Date.parse("2026-09-09T19:45:00.000Z"),
      false,
    );

    expect(state.tone).toBe("unknown");
    expect(state.headline).toBe("Activity uncertain");
  });

  it("demotes an expired stalled claim instead of presenting it as current", () => {
    const state = buildSessionLedgerState(
      session("open-stalled", {
        activity: "stalled",
        terminalAttached: true,
        observedAt: "2026-09-09T19:00:00.000Z",
        activityValidUntil: "2026-09-09T19:30:00.000Z",
      }),
      interaction,
      Date.parse("2026-09-09T19:45:00.000Z"),
      false,
    );

    expect(state.tone).toBe("unknown");
  });

  it("retracts a work claim for a host we observed offline", () => {
    const state = buildSessionLedgerState(
      session("open-host", {
        activity: "executing",
        terminalAttached: true,
        observedAt: "2026-09-09T19:00:00.000Z",
        activityValidUntil: "2026-09-09T20:00:00.000Z",
        hostState: "offline",
      }),
      interaction,
      0,
      true,
    );

    expect(state.tone).toBe("unknown");
    expect(state.detail).toBe(
      "The host is offline; the agent may still be running.",
    );
  });

  it("keeps a work claim while the machine reconnects", () => {
    const state = buildSessionLedgerState(
      session("open-host", {
        activity: "executing",
        terminalAttached: true,
        observedAt: "2026-09-09T19:00:00.000Z",
        activityValidUntil: "2026-09-09T20:00:00.000Z",
        hostState: "reconnecting",
      }),
      interaction,
      0,
      true,
    );

    expect(state.tone).toBe("working");
    expect(state.observation).toBe("Host is reconnecting");
  });

  it("leaves an idle session idle when its machine is offline", () => {
    const state = buildSessionLedgerState(
      session("open-host", {
        activity: "quiescent",
        terminalAttached: true,
        hostState: "offline",
      }),
      interaction,
      0,
      true,
    );

    // The host axis may retract a work claim; it may never invent an alarm
    // about a session that is simply idle.
    expect(state.tone).toBe("quiet");
  });

  it("keeps an open disconnected idle session as an exception, not a recording", () => {
    const state = buildSessionLedgerState(
      session("open-idle", {
        activity: "quiescent",
        terminalAttached: true,
      }),
      interaction,
      0,
      false,
    );

    expect(state.connection).toBe("reconnecting");
    expect(state.tone).toBe("quiet");
    expect(
      state.facts.some(
        (fact) => fact.label === "Transport" && fact.value === "reconnecting",
      ),
    ).toBe(true);
  });

  it("words the ledger facts for a reader: relative times, no raw states", () => {
    const stale = session("open-stale", {
      activity: "unknown",
      terminalAttached: true,
      activityValidUntil: "2026-09-09T19:30:10.689173Z",
      hostState: "reconnecting",
    });
    stale.session_state.host.observed_at = "2026-09-09T19:29:55.689173Z";

    const fact = (state: ReturnType<typeof buildSessionLedgerState>, label: string) =>
      state.facts.find((entry) => entry.label === label);
    const later = buildSessionLedgerState(
      stale,
      interaction,
      Date.parse("2026-09-09T19:45:00.000Z"),
      true,
    );

    // The served label once, not the label and the enum behind it; the exact
    // timestamps stay available on hover.
    expect(fact(later, "Provider evidence")).toEqual({
      label: "Provider evidence",
      value: "Activity unknown; expired 14m ago",
      title: "2026-09-09T19:30:10.689173Z",
    });
    expect(fact(later, "Host")).toEqual({
      label: "Host",
      value: "Reconnecting \u00B7 last changed 15m ago",
      title: "2026-09-09T19:29:55.689173Z",
    });
    expect(later.observation).toBe("Host is reconnecting");
    for (const entry of later.facts) {
      expect(entry.value).not.toMatch(/\d{4}-\d{2}-\d{2}T/);
    }

    const working = buildSessionLedgerState(
      session("open-work", {
        activity: "executing",
        terminalAttached: true,
        observedAt: "2026-09-09T19:00:00.000Z",
        activityValidUntil: "2026-09-09T19:00:20.000Z",
        hostState: "online",
      }),
      interaction,
      Date.parse("2026-09-09T19:00:08.000Z"),
      true,
    );

    // A label that names the tool keeps the activity axis beside it.
    expect(fact(working, "Provider evidence")?.value).toBe(
      "Using Shell \u00B7 Running; expires in 12s",
    );
    expect(fact(working, "Host")?.value).toBe("Online \u00B7 last changed not recorded");

    const idle = buildSessionLedgerState(
      session("open-idle", { activity: "quiescent", terminalAttached: true }),
      interaction,
      0,
      true,
    );

    expect(fact(idle, "Provider evidence")).toEqual({
      label: "Provider evidence",
      value: "Idle; not bounded",
      title: undefined,
    });
  });

  it("keeps an open history-set session recorded when no terminal is attached", () => {
    const state = buildSessionLedgerState(
      session("open-history", { activity: "quiescent" }),
      interaction,
      0,
      false,
    );

    expect(state.connection).toBe("recorded");
    expect(state.tone).toBe("quiet");
    expect(state.heartbeatAgeMs).toBeNull();
  });

  it("keeps closed history recorded and free of live receipt input", () => {
    const state = buildSessionLedgerState(
      session("closed", { closed: true }),
      interaction,
      0,
      false,
    );

    expect(state.connection).toBe("recorded");
    expect(state.heartbeatAgeMs).toBeNull();
    expect(state.receiptMarks).toHaveLength(0);
  });

  it("does not render an unanswerable stale question as a response wait", () => {
    const unanswerable = session("local-only-question", {
      activity: "quiescent",
      pendingInteraction: true,
    });
    unanswerable.session_state.pending_interaction!.can_respond = false;
    unanswerable.session_state.presentation.primary = {
      key: "idle",
      label: "Idle",
      tone: "idle",
      observed_at: null,
    };
    unanswerable.session_state.presentation.signal = mirrorServedSignal(
      unanswerable.session_state.presentation.primary,
      { activity: unanswerable.session_state.activity },
    );

    const state = buildSessionLedgerState(unanswerable, interaction, 0, false);

    expect(state.tone).toBe("quiet");
    expect(state.detail).not.toBe("A response is required before another message.");
  });

  it("keeps terminal failure visible instead of uncertain expired activity", () => {
    const failed = session("failed-run", {
      activity: "quiescent",
      activityValidUntil: "2026-09-09T18:59:00.000Z",
      pendingInteraction: true,
    });
    failed.session_state.pending_interaction!.can_respond = false;
    failed.session_state.run = { lifecycle: "ended", end_reason: "run_failed" };
    failed.session_state.presentation.primary = {
      key: "ended",
      label: "Run failed",
      tone: "blocked",
      observed_at: null,
    };

    const state = buildSessionLedgerState(
      failed,
      interaction,
      Date.parse("2026-09-09T19:00:00.000Z"),
      false,
    );

    expect(state.tone).toBe("quiet");
    expect(state.headline).toBe("Run failed");
  });
  it("removes the running clock when activity expires and freezes a confirmed turn duration", () => {
    const started = Date.parse("2026-09-09T19:00:00.000Z");
    const current = session("activity-clock", {
      activity: "executing",
      terminalAttached: true,
      observedAt: new Date(started).toISOString(),
    });
    current.session_state.activity.valid_until = new Date(
      started + 10_000,
    ).toISOString();
    current.session_state.presentation.signal = mirrorServedSignal(
      current.session_state.presentation.primary,
      { activity: current.session_state.activity },
    );
    expect(
      buildSessionLedgerState(current, interaction, started + 5_000, true)
        .elapsedSeconds,
    ).toBe(5);
    expect(
      buildSessionLedgerState(current, interaction, started + 11_000, true)
        .elapsedSeconds,
    ).toBeNull();

    // The server re-mints the primary with the activity; a quiescent loop is
    // served as Idle, never as a leftover "running" tone.
    current.session_state.activity.state = "quiescent";
    current.session_state.presentation.primary = { key: "idle", label: "Idle", tone: "idle" };
    current.session_state.presentation.signal = mirrorServedSignal(current.session_state.presentation.primary);
    expect(
      buildSessionLedgerState(current, interaction, started + 12_000, true)
        .elapsedSeconds,
    ).toBeNull();
    current.session_state.last_result_at = new Date(
      started + 12_000,
    ).toISOString();
    current.last_turn = {
      duration_ms: 12_000,
      ended_at: current.session_state.last_result_at,
    };
    expect(
      buildSessionLedgerState(current, interaction, started + 30_000, true)
        .elapsedSeconds,
    ).toBe(12);
    expect(
      buildSessionLedgerState(current, interaction, started + 60_000, true)
        .elapsedSeconds,
    ).toBe(12);
  });

  it("shows only a fresh literal command's first line, not an invented command from status prose", () => {
    const started = Date.parse("2026-09-09T19:00:00.000Z");
    const current = session("literal-command", {
      activity: "executing",
      terminalAttached: true,
      observedAt: new Date(started).toISOString(),
    });
    current.transcript_preview = {
      event_id: 1,
      text: "",
      tool_name: "Bash",
      tool_input_json: { command: "  make test\nmake validate" },
      event_origin: "tool",
      is_provisional: true,
      is_complete: false,
      is_stale: false,
    };
    const fresh = buildSessionLedgerState(
      current,
      interaction,
      started + 1000,
      true,
    );
    expect(fresh.detail).toBe("$ make test");
    expect(fresh.detailKind).toBe("literal");
    current.transcript_preview.is_stale = true;
    expect(
      buildSessionLedgerState(current, interaction, started + 1000, true)
        .detailKind,
    ).toBe("explanation");
  });

  it("prefixes `$ ` only for a Shell-label tool; other tools show their summary plainly", () => {
    const started = Date.parse("2026-09-09T19:00:00.000Z");
    const current = session("literal-summary", {
      activity: "executing",
      terminalAttached: true,
      observedAt: new Date(started).toISOString(),
    });
    const preview = (tool_name: string, tool_input_json: unknown) => ({
      event_id: 1,
      text: "",
      tool_name,
      tool_input_json,
      event_origin: "tool",
      is_provisional: true,
      is_complete: false,
      is_stale: false,
    });
    const detail = () => buildSessionLedgerState(current, interaction, started + 1000, true).detail;

    current.transcript_preview = preview("run_command", { command: "pkill -f train.py" });
    expect(detail()).toBe("$ pkill -f train.py");

    current.transcript_preview = preview("manage_task", { summary: "Stop task-22740" });
    expect(detail()).toBe("Stop task-22740");

    // An older server wraps every console tool as `command`; a non-shell tool
    // still never reads as a shell line.
    current.transcript_preview = preview("update_steps", { command: '{"Action":"kill"}' });
    expect(detail()).toBe('{"Action":"kill"}');
  });
});

describe("SessionRuntimeStrip provider recovery notices", () => {
  it("does not announce initial, heartbeat-only, or stale reconnect states", () => {
    const initial = advanceProviderEvidenceTransition(null, working(), null);
    expect(initial.noticeAction).toBe("clear");
    expect(initial.notice).toBeNull();

    const interrupted = advanceProviderEvidenceTransition(
      initial.snapshot,
      working({ streamConnected: false }),
      null,
    );
    expect(interrupted.noticeAction).toBe("clear");
    expect(interrupted.notice).toBeNull();

    const heartbeatReconnect = advanceProviderEvidenceTransition(
      interrupted.snapshot,
      working(),
      null,
    );
    expect(heartbeatReconnect.noticeAction).toBe("clear");
    expect(heartbeatReconnect.notice).toBeNull();
  });

  it("announces only a refreshed provider observation after interruption", () => {
    const initial = advanceProviderEvidenceTransition(null, working(), null);
    const interrupted = advanceProviderEvidenceTransition(
      initial.snapshot,
      working({ streamConnected: false }),
      null,
    );
    const recovered = advanceProviderEvidenceTransition(
      interrupted.snapshot,
      working({
        providerEvidenceIdentity: evidence("2026-09-09T19:00:03.000Z"),
      }),
      null,
    );
    expect(recovered.noticeAction).toBe("show");
    expect(recovered.notice).not.toBeNull();
  });

  it("does not treat the first observed work as recovery", () => {
    const initialUnknown = advanceProviderEvidenceTransition(
      null,
      working({
        tone: "unknown",
        hadObservedWork: false,
        providerEvidenceIdentity: null,
      }),
      null,
    );
    const firstWork = advanceProviderEvidenceTransition(
      initialUnknown.snapshot,
      working({
        providerEvidenceIdentity: evidence("2026-09-09T19:00:01.000Z"),
      }),
      null,
    );
    expect(firstWork.noticeAction).toBe("clear");
    expect(firstWork.notice).toBeNull();
  });

  it("owns completion, new-work clearing, and routine-update retention", () => {
    const started = advanceProviderEvidenceTransition(null, working(), null);
    const completed = advanceProviderEvidenceTransition(
      started.snapshot,
      working({
        tone: "quiet",
        resultAt: "2026-09-09T19:00:04.000Z",
      }),
      "success",
    );
    expect(completed.noticeAction).toBe("show");
    expect(completed.notice).not.toBeNull();

    const newWork = advanceProviderEvidenceTransition(
      completed.snapshot,
      working({
        resultAt: completed.snapshot.resultAt,
        providerEvidenceIdentity: evidence("2026-09-09T19:00:05.000Z"),
      }),
      null,
    );
    expect(newWork.noticeAction).toBe("clear");
    expect(newWork.notice).toBeNull();

    const routineUpdate = advanceProviderEvidenceTransition(
      newWork.snapshot,
      working({
        resultAt: newWork.snapshot.resultAt,
        providerEvidenceIdentity: evidence("2026-09-09T19:00:06.000Z"),
      }),
      null,
    );
    expect(routineUpdate.noticeAction).toBe("retain");
    expect(routineUpdate.notice).toBeNull();
  });

  it("clears approval and disconnect transitions without announcing recovery", () => {
    const started = advanceProviderEvidenceTransition(null, working(), null);
    const approval = advanceProviderEvidenceTransition(
      started.snapshot,
      working({ tone: "attention" }),
      null,
    );
    expect(approval.noticeAction).toBe("clear");
    expect(approval.notice).toBeNull();

    const disconnected = advanceProviderEvidenceTransition(
      approval.snapshot,
      working({ tone: "attention", streamConnected: false }),
      null,
    );
    expect(disconnected.noticeAction).toBe("clear");
    expect(disconnected.notice).toBeNull();
  });

  it("clears a notice when the viewed session changes", () => {
    const first = advanceProviderEvidenceTransition(null, working(), null);
    const switched = advanceProviderEvidenceTransition(
      first.snapshot,
      working({ sessionId: "session-2" }),
      null,
    );
    expect(switched.noticeAction).toBe("clear");
    expect(switched.notice).toBeNull();
  });
});

describe("withObservationAge", () => {
  const nowMs = Date.parse("2026-09-10T00:00:00.000Z");
  const stale = (observedAt: string | null) => ({
    key: "no_recent_activity",
    observed_at: observedAt,
  });

  it("puts the age of a stale observation on the headline", () => {
    expect(
      withObservationAge(
        "Last observed idle",
        stale("2026-09-09T21:00:00.000Z"),
        nowMs,
      ),
    ).toBe("Last observed idle \u00B7 3h ago");
  });

  it("uses minutes and days at the right scales", () => {
    expect(
      withObservationAge(
        "Last observed idle",
        stale("2026-09-09T23:48:00.000Z"),
        nowMs,
      ),
    ).toBe("Last observed idle \u00B7 12m ago");
    expect(
      withObservationAge(
        "Last observed idle",
        stale("2026-09-07T00:00:00.000Z"),
        nowMs,
      ),
    ).toBe("Last observed idle \u00B7 3d ago");
    expect(
      withObservationAge(
        "Last observed idle",
        stale("2026-09-09T23:59:40.000Z"),
        nowMs,
      ),
    ).toBe("Last observed idle \u00B7 just now");
  });

  it("leaves every other headline alone", () => {
    expect(
      withObservationAge(
        "Using Bash",
        { key: "executing", observed_at: "2026-09-09T21:00:00.000Z" },
        nowMs,
      ),
    ).toBe("Using Bash");
    expect(withObservationAge("Idle", null, nowMs)).toBe("Idle");
  });

  it("does not invent an age it cannot compute", () => {
    expect(withObservationAge("Last observed idle", stale(null), nowMs)).toBe(
      "Last observed idle",
    );
    expect(
      withObservationAge("Last observed idle", stale("not a date"), nowMs),
    ).toBe("Last observed idle");
    // A clock skewed into the future is not a negative age.
    expect(
      withObservationAge(
        "Last observed idle",
        stale("2026-09-10T00:05:00.000Z"),
        nowMs,
      ),
    ).toBe("Last observed idle");
  });
});

describe("SessionRuntimeStrip evidence expiry", () => {

  it("demotes an active parent after its evidence expires", () => {
    const started = Date.parse("2026-09-09T19:00:00.000Z");
    const current = session("served-label", {
      activity: "thinking",
      tool: "Bash",
      terminalAttached: true,
      observedAt: new Date(started).toISOString(),
      activityValidUntil: new Date(started + 10_000).toISOString(),
    });
    const fresh = buildSessionLedgerState(current, interaction, started + 5_000, true);
    expect(fresh.tone).toBe("working");
    const expired = buildSessionLedgerState(current, interaction, started + 11_000, true);
    expect(expired.tone).toBe("unknown");
  });
});

describe("SessionRuntimeStrip background registry", () => {
  it("keeps delegation independent, expires to unknown, and distinguishes explicit empty", () => {
    const start = Date.parse("2026-09-09T19:00:00Z");
    const current = session("background", {
      activity: "quiescent",
      terminalAttached: true,
      observedAt: new Date(start).toISOString(),
      activityValidUntil: new Date(start + 5_000).toISOString(),
    });
    current.session_state.delegation = {
      state: "pending",
      count: 1,
      kinds: { monitor: 1 },
      observed_at: new Date(start).toISOString(),
      valid_until: new Date(start + 20_000).toISOString(),
      items: [{
        id: "monitor-1",
        kind: "monitor",
        status: "running",
        first_observed_at: new Date(start).toISOString(),
      }],
    };
    const fresh = buildSessionLedgerState(current, interaction, start + 10_000, true).backgroundInspector!;
    expect(fresh.count).toBe(1);
    expect(fresh.tasks[0].latestActivityAt).toBeNull();
    current.session_state.delegation.kinds = {};
    expect(buildSessionLedgerState(current, interaction, start + 10_000, true).backgroundInspector!.subagentCount).toBeNull();
    current.session_state.delegation.kinds = { shell: 1 };
    expect(buildSessionLedgerState(current, interaction, start + 10_000, true).backgroundInspector!.subagentCount).toBe(0);
    const expired = buildSessionLedgerState(current, interaction, start + 21_000, true).backgroundInspector!;
    expect(expired.count).toBeNull();
    expect(expired.subagentCount).toBeNull();
    expect(expired.tasks).toEqual([]);
    current.session_state.delegation = {
      ...current.session_state.delegation,
      state: "none",
      count: 0,
      kinds: {},
      items: [],
      valid_until: new Date(start + 30_000).toISOString(),
    };
    expect(buildSessionLedgerState(current, interaction, start + 22_000, true).backgroundInspector!.count).toBe(0);
  });

  it("surfaces lead subagent description and current tool in detail when delegated_work is primary", () => {
    const start = Date.parse("2026-09-09T19:00:00Z");
    const current = session("delegated-detail", {
      activity: "quiescent",
      terminalAttached: true,
      observedAt: new Date(start).toISOString(),
      activityValidUntil: new Date(start + 5_000).toISOString(),
    });
    current.session_state.delegation = {
      state: "pending",
      count: 2,
      kinds: { subagent: 1, shell: 1 },
      observed_at: new Date(start).toISOString(),
      valid_until: new Date(start + 60_000).toISOString(),
      items: [
        {
          id: "shell-1",
          kind: "shell",
          status: "running",
          description: "make dev",
          first_observed_at: new Date(start).toISOString(),
        },
        {
          id: "agent-1",
          kind: "subagent",
          status: "running",
          description: "Rebasing worktree and rerunning make validate",
          first_observed_at: new Date(start).toISOString(),
          native_progress: {
            observed_at: new Date(start + 2_000).toISOString(),
            status: "running",
            current_tool: "Bash",
            step_label: "Running a command",
          },
        },
      ],
    };
    const primary = {
      key: "delegated_work",
      label: "Background · 1 agent · 1 command",
      tone: "active",
      observed_at: new Date(start).toISOString(),
    };
    current.session_state.presentation = {
      primary,
      signal: mirrorServedSignal(primary, {
        delegation: current.session_state.delegation,
      }),
      access: current.session_state.presentation.access,
    };
    const state = buildSessionLedgerState(current, interaction, start + 10_000, true);
    expect(state.tone).toBe("working");
    expect(state.detailKind).toBe("delegated");
    expect(state.detail).toBe("Rebasing worktree and rerunning make validate · Running a command (+1 more)");

    current.session_state.delegation.count = 4;
    const capped = buildSessionLedgerState(current, interaction, start + 10_000, true);
    expect(capped.detail).toBe("Rebasing worktree and rerunning make validate · Running a command (+3 more)");
  });

  it("shows passive shell command detail in quiet tone without animating work", () => {
    const start = Date.parse("2026-09-09T19:00:00Z");
    const current = session("passive-shell-detail", {
      activity: "quiescent",
      terminalAttached: true,
      observedAt: new Date(start).toISOString(),
      activityValidUntil: new Date(start + 5_000).toISOString(),
    });
    current.session_state.delegation = {
      state: "pending",
      count: 1,
      kinds: { shell: 1 },
      observed_at: new Date(start).toISOString(),
      valid_until: new Date(start + 60_000).toISOString(),
      items: [
        {
          id: "shell-1",
          kind: "shell",
          status: "running",
          description: "Wait for QA deploy",
          first_observed_at: new Date(start).toISOString(),
        },
      ],
    };
    const primary = {
      key: "delegated_work",
      label: "Background · 1 command",
      tone: "idle",
      observed_at: new Date(start).toISOString(),
    };
    current.session_state.presentation = {
      primary,
      signal: mirrorServedSignal(primary, {
        delegation: current.session_state.delegation,
      }),
      access: current.session_state.presentation.access,
    };
    const state = buildSessionLedgerState(current, interaction, start + 10_000, true);
    expect(state.tone).toBe("quiet");
    expect(state.animateWork).toBe(false);
    expect(state.detailKind).toBe("delegated");
    expect(state.detail).toBe("Wait for QA deploy");
  });
});
