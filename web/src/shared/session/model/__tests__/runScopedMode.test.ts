import { describe, expect, it } from "vitest";
import { getSessionInteractionCapabilities } from "../interaction";
import type { AgentSession } from "@/shared/api/agents";

function makeEndedHelmSession(startTurnState: "available" | "unavailable", startTurnReason: string | null = null): AgentSession {
  return {
    id: "7b792cb8-4ce8-433e-8c78-8b2f69dede27",
    provider: "antigravity",
    device_id: "cinder",
    environment: "development",
    project: "zerg",
    started_at: "2026-12-05T10:00:00Z",
    ended_at: "2026-12-05T10:41:00Z",
    user_messages: 3,
    assistant_messages: 3,
    tool_calls: 12,
    capabilities: {
      composer_enabled: startTurnState === "available",
      composer_placeholder: "Message",
      target_machine_name: startTurnState === "available" ? "cinder" : null,
      target_machine_online: startTurnState === "available" ? true : null,
      continuation_escalates_approval: startTurnState === "available",
      composer_disabled_reason:
        startTurnState === "available"
          ? null
          : "This session's run has ended.",
      input_mode: startTurnState === "available" ? "console" : "read_only",
      can_start_turn: startTurnState === "available",
      can_send_input: startTurnState === "available",
      can_resume: false,
    },
    session_state: {
      state_contract_version: 2,
      presentation_policy_version: 9,
      commit_seq: 42,
      mode: "helm",
      disposition: { state: "open" },
      launch: null,
      run: {
        id: "run-1",
        lifecycle: "ended",
        started_at: "2026-12-05T10:00:00Z",
        ended_at: "2026-12-05T10:41:00Z",
        end_reason: "user_closed",
      },
      activity: { state: "unknown" },
      delegation: { state: "none", count: 0, kinds: [] },
      control: {
        ownership: "owned",
        connection: "unknown",
        actions: {
          start_turn: { state: startTurnState, reason: startTurnReason },
          send_input: { state: "unavailable", reason: "control_unknown" },
          interrupt: { state: "unavailable", reason: "control_unknown" },
          terminate: { state: "unavailable", reason: "control_unknown" },
          reattach: { state: "unavailable", reason: "reattach_unavailable" },
          resume: { state: "unavailable", reason: "unsupported" },
          branch: { state: "unavailable", reason: "unsupported" },
        },
      },
      pending_interaction: null,
      transcript: {
        convergence: "current",
        transcript_revision: 12,
        searchable: true,
        live_observation: false,
      },
      host: { state: "online" },
      working_set: "history",
      unread: false,
      presentation: {
        primary: startTurnState === "available"
          ? { key: "idle", label: "Idle", tone: "idle" }
          : { key: "ended", label: "Ended", tone: "closed" },
        access: null,
        signal: { state: startTurnState === "available" ? "quiet" : "closed" },
      },
    },
  } as unknown as AgentSession;
}

describe("run-scoped Helm -> Console interaction capabilities", () => {
  it("enables the composer for an ended Helm session when start_turn is available", () => {
    const result = getSessionInteractionCapabilities({
      session: makeEndedHelmSession("available"),
    });
    expect(result.mode).toBe("managed_local");
    expect(result.composerDisabledReason).toBeNull();
    expect(result.notice).toBeNull();
    expect(result.submitLabel).toBe("Send");
  });

  it("shows Run ended notice when start_turn is unavailable on an ended Helm session", () => {
    const result = getSessionInteractionCapabilities({
      session: makeEndedHelmSession("unavailable", "adapter_unavailable"),
    });
    expect(result.mode).toBe("managed_local_unavailable");
    expect(result.notice?.title).toBe("Run ended");
    expect(result.composerDisabledReason).toBe("This session's run has ended.");
  });
});
