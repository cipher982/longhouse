type SessionCapabilities = {
  live_control_available: boolean;
  host_reattach_available: boolean;
  reply_to_live_session_available: boolean;
};

type SessionStateFacts = {
  state_contract_version: 1;
  presentation_policy_version: 1;
  mode: "shadow" | "helm" | "console" | "unknown";
  disposition: { state: "open" | "closed"; closed_at?: string | null; close_reason?: string | null };
  run: { lifecycle: "running" | "ended" | "unknown"; started_at?: string | null; ended_at?: string | null } | null;
  activity: { state: string; raw_kind?: string | null; tool?: string | null; observed_at?: string | null; valid_until?: string | null };
  control: {
    ownership: "owned" | "unowned";
    connection: string;
    actions: Record<string, { state: "available" | "unavailable" | "unknown"; reason?: string | null }>;
  };
  pending_interaction: { id: string; kind: "approval"; opened_at: string; can_respond: boolean } | null;
  working_set?: "open" | "history";
  unread?: boolean;
  last_result_at?: string | null;
  last_result_outcome?: string | null;
  done_at?: string | null;
  transcript: { convergence: "current"; searchable: boolean; live_observation: boolean };
  host: { state: string; observed_at?: string | null };
  presentation: {
    primary: { key: string; label: string; tone: string; observed_at?: string | null } | null;
    access: { key: string; label: string; tone: string; observed_at?: string | null } | null;
    transcript: null;
  };
};

type SessionLivenessFacts = {
  control_path: "managed" | "unmanaged";
  process_state: "running" | "closed" | "unknown";
  host: {
    state: "online" | "stale" | "offline" | "unknown";
    last_seen_at?: string | null;
    source?: string | null;
  };
  process: {
    status: "observed" | "not_observed" | "unknown";
    pid?: number | null;
    process_start_time?: string | null;
    observed_at?: string | null;
    last_seen_at?: string | null;
    source_mtime?: string | null;
    source_path?: string | null;
    reason?: string | null;
    source?: string | null;
  };
  phase: {
    kind?: string | null;
    tool?: string | null;
    source?: string | null;
    observed_at?: string | null;
    expires_at?: string | null;
  };
  activity: {
    last_transcript_at?: string | null;
    last_runtime_signal_at?: string | null;
    last_progress_at?: string | null;
  };
  lifecycle: {
    state: "open" | "closed" | "unknown";
    reason?: string | null;
    observed_at?: string | null;
  };
};

type AgentSession = {
  id: string;
  provider: string;
  project: string | null;
  device_id: string | null;
  environment: string | null;
  cwd: string | null;
  git_repo: string | null;
  git_branch: string | null;
  started_at: string;
  ended_at: string | null;
  last_activity_at: string | null;
  timeline_anchor_at: string | null;
  runtime_phase?: string | null;
  phase_started_at?: string | null;
  last_progress_at?: string | null;
  runtime_source?: string | null;
  terminal_state?: string | null;
  runtime_version?: number | null;
  status?: string | null;
  presence_state?: string | null;
  presence_tool?: string | null;
  presence_updated_at?: string | null;
  last_live_at?: string | null;
  display_phase?: string | null;
  active_tool?: string | null;
  confidence?: string | null;
  runtime_facts?: SessionLivenessFacts | null;
  transcript_preview?: {
    event_id: number;
    text: string;
    event_origin: string;
    timestamp: string;
    is_provisional: boolean;
    is_complete: boolean;
    content_cursor?: string | null;
    is_stale: boolean;
    stale_reason?: "freshness_window_expired" | "missing_preview_timestamp" | "superseded_by_durable" | null;
  } | null;
  user_messages: number;
  assistant_messages: number;
  tool_calls: number;
  summary: string | null;
  summary_title: string | null;
  anchor_title?: string | null;
  timeline_title?: string | null;
  first_user_message: string | null;
  match_event_id?: number | null;
  match_snippet?: string | null;
  match_role?: string | null;
  match_score?: number | null;
  thread_root_session_id: string;
  thread_head_session_id: string;
  thread_continuation_count: number;
  continued_from_session_id: string | null;
  continuation_kind: string | null;
  origin_label: string | null;
  home_label: string | null;
  branched_from_event_id: number | null;
  is_writable_head: boolean;
  control: {
    managed_transport: "claude_channel_bridge" | "codex_app_server" | null;
    device_id: string | null;
    attach_command?: string | null;
  } | null;
  capabilities: SessionCapabilities;
  session_state: SessionStateFacts;
  runtime_display: Record<string, unknown>;
  timeline_card: Record<string, unknown>;
};

type TimelineSessionCard = {
  thread_id: string;
  timeline_anchor_at: string | null;
  head: AgentSession;
  continuation_count: number;
  started_origin_label: string | null;
  head_origin_label: string | null;
};

type TimelineSessionsListResponse = {
  sessions: TimelineSessionCard[];
  total: number;
  has_real_sessions: boolean;
  coverage?: {
    indexed_sessions: number;
    expected_sessions: number;
    complete: boolean;
    lagging_sessions: number;
  };
  history_imports?: Array<{
    device_id: string;
    history_import: {
      state: string;
      progress?: {
        providers: Array<{
          unit: "bytes" | "records" | "unknown";
          observed_units: number;
          acknowledged_units: number;
          exact_total: boolean;
          inventory_coverage_complete: boolean;
        }>;
      };
    };
  }>;
};

type AgentFiltersResponse = {
  projects: string[];
  providers: string[];
  machines: string[];
};

function makeCapabilities(overrides: Partial<SessionCapabilities> = {}): SessionCapabilities {
  return {
    live_control_available: false,
    host_reattach_available: false,
    reply_to_live_session_available: false,
    ...overrides,
  };
}

function makeRuntimeFacts(overrides: Partial<SessionLivenessFacts> = {}): SessionLivenessFacts {
  return {
    control_path: "unmanaged",
    process_state: "unknown",
    host: {
      state: "unknown",
      last_seen_at: null,
      source: null,
    },
    process: {
      status: "unknown",
      pid: null,
      process_start_time: null,
      observed_at: null,
      last_seen_at: null,
      source_mtime: null,
      source_path: null,
      reason: null,
      source: null,
    },
    phase: {
      kind: null,
      tool: null,
      source: null,
      observed_at: null,
      expires_at: null,
    },
    activity: {
      last_transcript_at: null,
      last_runtime_signal_at: null,
      last_progress_at: null,
    },
    lifecycle: {
      state: "unknown",
      reason: null,
      observed_at: null,
    },
    ...overrides,
  };
}

function canonicalState(session: Omit<AgentSession, "session_state" | "runtime_display" | "timeline_card">): SessionStateFacts {
  const owned = session.control != null || session.capabilities.live_control_available || session.capabilities.host_reattach_available;
  const closed = session.terminal_state === "user_closed";
  const liveActivity = session.confidence === "live";
  const rawActivity = liveActivity ? session.presence_state : null;
  const activity = rawActivity === "running"
    ? "executing"
    : rawActivity === "thinking"
      ? "thinking"
      : rawActivity === "idle" || rawActivity === "needs_user"
        ? "quiescent"
        : rawActivity === "blocked" || rawActivity === "stalled"
          ? rawActivity
          : "unknown";
  const primary = closed
    ? { key: "closed", label: "Closed", tone: "closed", observed_at: session.timeline_anchor_at }
    : activity === "executing"
      ? { key: "executing", label: session.active_tool ? `Using ${session.active_tool}` : "Running", tone: "running", observed_at: session.presence_updated_at }
      : activity === "thinking"
        ? { key: "thinking", label: "Thinking", tone: "thinking", observed_at: session.presence_updated_at }
        : activity === "quiescent"
          ? { key: "idle", label: "Idle", tone: "idle", observed_at: session.presence_updated_at }
          : activity === "stalled"
            ? { key: "stalled", label: "Stalled", tone: "stalled", observed_at: session.presence_updated_at }
            : { key: "activity_unknown", label: "Activity unknown", tone: "quiet", observed_at: null };
  const accessKey = session.capabilities.live_control_available
    ? "live_control"
    : session.capabilities.host_reattach_available
      ? "reattach"
      : "observe_only";
  const access = accessKey === "live_control"
    ? { key: accessKey, label: "Live control", tone: "live", observed_at: session.presence_updated_at }
    : accessKey === "reattach"
      ? { key: accessKey, label: "Reattach", tone: "reattach", observed_at: session.presence_updated_at }
      : { key: accessKey, label: "Observe only", tone: "observe", observed_at: null };
  const available = { state: "available" as const };
  const unavailable = { state: "unavailable" as const, reason: owned ? "not_granted" : "observe_only" };
  return {
    state_contract_version: 1,
    presentation_policy_version: 1,
    mode: owned ? "helm" : "shadow",
    disposition: closed
      ? { state: "closed", closed_at: session.timeline_anchor_at, close_reason: "user_closed" }
      : { state: "open", closed_at: null, close_reason: null },
    run: {
      lifecycle: closed || session.terminal_state ? "ended" : "running",
      started_at: session.started_at,
      ended_at: closed || session.terminal_state ? session.timeline_anchor_at : null,
    },
    activity: {
      state: activity,
      raw_kind: session.presence_state,
      tool: activity === "executing" ? session.active_tool : null,
      observed_at: session.presence_updated_at,
      valid_until: session.runtime_facts?.phase.expires_at,
    },
    control: {
      ownership: owned ? "owned" : "unowned",
      connection: session.capabilities.live_control_available
        ? "connected"
        : session.capabilities.host_reattach_available
          ? "disconnected"
          : "not_applicable",
      actions: {
        send_input: session.capabilities.live_control_available ? available : unavailable,
        interrupt: session.capabilities.live_control_available ? available : unavailable,
        terminate: session.capabilities.live_control_available ? available : unavailable,
        reattach: session.capabilities.host_reattach_available && !session.capabilities.live_control_available ? available : unavailable,
        resume: unavailable,
      },
    },
    pending_interaction: null,
    working_set: !closed && (activity === "executing" || activity === "thinking") ? "open" : "history",
    transcript: { convergence: "current", searchable: true, live_observation: !owned && activity !== "unknown" },
    host: { state: session.runtime_facts?.host.state ?? "unknown", observed_at: session.runtime_facts?.host.last_seen_at },
    presentation: { primary, access, transcript: null },
  };
}

function compatRuntimeDisplay(state: SessionStateFacts): Record<string, unknown> {
  const primary = state.presentation.primary;
  const activity = state.activity.state;
  return {
    truth_tier: activity === "unknown" ? "none" : "fresh",
    signal_tier: activity === "unknown" ? "none" : "phase_signal",
    state: activity === "executing" ? "running" : activity === "quiescent" ? "idle" : activity === "unknown" ? null : activity,
    tone: primary?.tone ?? "inactive",
    headline: primary?.label ?? "Activity unknown",
    detail: null,
    phase_label: primary?.label ?? "Activity unknown",
    compact_tool_label: state.activity.tool ?? null,
    is_live: activity === "thinking" || activity === "executing",
    is_executing: activity === "thinking" || activity === "executing",
    needs_attention: false,
    is_idle: activity === "quiescent" || state.disposition.state === "closed",
    is_stalled: activity === "stalled",
    is_managed_local_truth: state.mode === "helm",
    has_signal: primary != null,
    control_path: state.control.ownership === "owned" ? "managed" : "unmanaged",
    activity_recency: activity === "unknown" ? "none" : "live",
    lifecycle: state.disposition.state,
    host_state: state.host.state,
    terminal_reason: state.disposition.close_reason ?? null,
    pause_request: null,
  };
}


/**
 * Mirror of the server's `session_state_contract._signal`. Fixtures stand in for
 * a real host, so every session state they serve carries the attention axis
 * the host would, recomputed from the headline after any hand edit.
 */
export function withServedSignal<T>(state: T): T {
  const facts = state as unknown as {
    presentation?: { primary?: { key: string; tone: string } | null } & Record<string, unknown>;
    activity?: { state?: string | null; valid_until?: string | null } | null;
    delegation?: { valid_until?: string | null } | null;
  };
  if (!facts?.presentation) return state;
  const primary = facts.presentation.primary;
  const activityState = facts.activity?.state;
  let signal: { state: string; valid_until: string | null };
  if (!primary) signal = { state: "unknown", valid_until: null };
  else if (primary.key === "closed") signal = { state: "closed", valid_until: null };
  else if (primary.tone === "blocked" || primary.tone === "stalled") {
    signal = { state: "attention", valid_until: primary.key === "stalled" ? (facts.activity?.valid_until ?? null) : null };
  } else if (primary.tone === "running" || primary.tone === "thinking" || primary.tone === "active") {
    signal = {
      state: "working",
      valid_until: primary.key === "delegated_work"
        ? (facts.delegation?.valid_until ?? null)
        : activityState === "thinking" || activityState === "executing"
          ? (facts.activity?.valid_until ?? null)
          : null,
    };
  } else if (primary.key === "delegated_work" && primary.tone === "idle") {
    signal = { state: "quiet", valid_until: facts.delegation?.valid_until ?? null };
  } else if (primary.key === "idle" || primary.key === "ready" || primary.key === "ended") {
    signal = { state: "quiet", valid_until: null };
  } else signal = { state: "unknown", valid_until: null };
  return { ...facts, presentation: { ...facts.presentation, signal } } as unknown as T;
}

function makeSession(overrides: Partial<AgentSession> = {}): AgentSession {
  const now = "2026-04-15T16:12:00Z";
  const session = {
    id: "session-1",
    provider: "codex",
    project: "zerg",
    device_id: "device-cinder",
    environment: "development",
    cwd: "/Users/example/git/zerg",
    git_repo: "https://github.com/cipher982/longhouse.git",
    git_branch: "main",
    started_at: "2026-04-15T15:10:00Z",
    ended_at: null,
    last_activity_at: now,
    timeline_anchor_at: now,
    runtime_phase: null,
    phase_started_at: null,
    last_progress_at: now,
    runtime_source: null,
    terminal_state: null,
    runtime_version: 1,
    status: "completed",
    presence_state: null,
    presence_tool: null,
    presence_updated_at: null,
    last_live_at: null,
    display_phase: null,
    active_tool: null,
    confidence: null,
    runtime_facts: null,
    transcript_preview: null,
    user_messages: 10,
    assistant_messages: 10,
    tool_calls: 6,
    summary:
      "Completed timeline cleanup and follow-up fixes after reviewing mobile card composition.",
    summary_title: "Cleanup sessions page",
    anchor_title: "Cleanup sessions page",
    timeline_title: "Cleanup sessions page",
    first_user_message: "Clean up the sessions page card layout.",
    match_event_id: null,
    match_snippet: null,
    match_role: null,
    match_score: null,
    thread_root_session_id: "thread-1",
    thread_head_session_id: "thread-1",
    thread_continuation_count: 1,
    continued_from_session_id: null,
    continuation_kind: null,
    origin_label: "cinder",
    home_label: "On this Mac",
    branched_from_event_id: null,
    is_writable_head: true,
    control: null,
    capabilities: makeCapabilities(),
    ...overrides,
  } as Omit<AgentSession, "session_state" | "runtime_display" | "timeline_card">;
  const state = withServedSignal(overrides.session_state ?? canonicalState(session));
  const runtimeDisplay = overrides.runtime_display ?? compatRuntimeDisplay(state);
  return {
    ...session,
    session_state: state,
    runtime_display: runtimeDisplay,
    timeline_card: {
      ownership: { label: state.control.ownership === "owned" ? "Managed" : "Unmanaged", tone: "neutral" },
      status: { label: state.presentation.primary?.label ?? "Activity unknown", tone: state.presentation.primary?.tone ?? "inactive", seen_at: state.presentation.primary?.observed_at ?? null, seen_at_prefix: "Updated" },
      border_tone: state.presentation.primary?.tone ?? "inactive",
    },
  };
}

export function makeTimelineCard(
  overrides: Partial<AgentSession> = {},
  cardOverrides: Partial<TimelineSessionCard> = {},
): TimelineSessionCard {
  const head = cardOverrides.head ?? makeSession(overrides);

  return {
    thread_id: head.thread_root_session_id,
    timeline_anchor_at: head.timeline_anchor_at || head.last_activity_at || head.started_at,
    head,
    continuation_count: head.thread_continuation_count,
    started_origin_label: head.origin_label || head.environment,
    head_origin_label: head.origin_label || head.environment,
    ...cardOverrides,
  };
}

export function buildTimelineCardStressFixture(): {
  sessions: TimelineSessionsListResponse;
  filters: AgentFiltersResponse;
} {
  const liveCodex = makeTimelineCard(
    {
      id: "live-codex-head",
      thread_root_session_id: "thread-live-codex",
      thread_head_session_id: "thread-live-codex",
      provider: "codex",
      project: "zerg",
      git_branch: "main",
      started_at: "2026-04-15T15:16:00Z",
      last_activity_at: "2026-04-15T16:11:35Z",
      timeline_anchor_at: "2026-04-15T16:11:35Z",
      user_messages: 12,
      assistant_messages: 12,
      tool_calls: 94,
      summary_title: "Secure Hybrid Auth Shipped: Web, iOS, and Deployments",
      summary:
        "Delivered unified hybrid auth architecture with /login route, refactored web components, and integrated iOS updates including post-review fixes.",
      transcript_preview: {
        event_id: 1001,
        text:
          "I have the provisional event preview visible on the timeline now; this should arrive before the slower durable transcript poll catches up.",
        event_origin: "live_provisional",
        timestamp: "2026-04-15T16:11:39Z",
        is_provisional: true,
        is_complete: false,
        content_cursor: "codex_bridge_live:live-codex-head:fixture-live-thread:fixture-live-turn:24",
        is_stale: false,
        stale_reason: null,
      },
      status: "working",
      presence_state: "running",
      presence_tool: "mcp__hatch__hatch_codex",
      active_tool: "mcp__hatch__hatch_codex",
      presence_updated_at: "2026-04-15T16:11:35Z",
      last_live_at: "2026-04-15T16:11:35Z",
      runtime_source: "managed_local_transport",
      confidence: "live",
      display_phase: "Running mcp__hatch__hatch_codex",
      runtime_facts: makeRuntimeFacts({
        control_path: "managed",
        host: {
          state: "online",
          last_seen_at: "2026-04-15T16:11:35Z",
          source: "machine_heartbeat",
        },
        phase: {
          kind: "running",
          tool: "mcp__hatch__hatch_codex",
          source: "managed_local_transport",
          observed_at: "2026-04-15T16:11:35Z",
          expires_at: "2026-04-15T16:26:35Z",
        },
        activity: {
          last_transcript_at: "2026-04-15T16:11:35Z",
          last_runtime_signal_at: "2026-04-15T16:11:35Z",
          last_progress_at: null,
        },
        lifecycle: {
          state: "open",
          reason: "phase_observed",
          observed_at: "2026-04-15T16:11:35Z",
        },
      }),
      origin_label: "cinder",
      home_label: "On this Mac",
      capabilities: makeCapabilities({
        live_control_available: true,
        host_reattach_available: true,
        reply_to_live_session_available: true,
      }),
      control: {
        managed_transport: "codex_app_server",
        device_id: null,
        attach_command: "longhouse codex --attach live-codex-head",
      },
    },
    {
      head_origin_label: "cinder",
      started_origin_label: "cinder",
    },
  );

  const idleClaude = makeTimelineCard(
    {
      id: "idle-claude-head",
      thread_root_session_id: "thread-idle-claude",
      thread_head_session_id: "thread-idle-claude",
      provider: "claude",
      project: "zerg",
      git_branch: "main",
      started_at: "2026-04-15T15:05:00Z",
      last_activity_at: "2026-04-15T16:10:00Z",
      timeline_anchor_at: "2026-04-15T16:10:00Z",
      user_messages: 25,
      assistant_messages: 25,
      tool_calls: 90,
      summary_title: "Zerg Audits, Cleanup, TUI Implementation, and Install Fix",
      summary:
        "Completed audits of 16 docket items closing 10 and archiving others, deleted obsolete docker files, implemented SSO cleanup, and fixed install flow regressions.",
      status: "idle",
      presence_state: "idle",
      presence_updated_at: "2026-04-15T16:10:00Z",
      last_live_at: "2026-04-15T16:10:00Z",
      runtime_source: "managed_local_transport",
      confidence: "live",
      display_phase: "Idle",
      runtime_facts: makeRuntimeFacts({
        control_path: "managed",
        host: {
          state: "online",
          last_seen_at: "2026-04-15T16:10:00Z",
          source: "machine_heartbeat",
        },
        phase: {
          kind: "idle",
          tool: null,
          source: "managed_local_transport",
          observed_at: "2026-04-15T16:10:00Z",
          expires_at: "2026-04-15T16:25:00Z",
        },
        activity: {
          last_transcript_at: "2026-04-15T16:10:00Z",
          last_runtime_signal_at: "2026-04-15T16:10:00Z",
          last_progress_at: null,
        },
        lifecycle: {
          state: "open",
          reason: "phase_observed",
          observed_at: "2026-04-15T16:10:00Z",
        },
      }),
      origin_label: "cinder",
      home_label: "On this Mac",
      capabilities: makeCapabilities({
        live_control_available: true,
        host_reattach_available: true,
        reply_to_live_session_available: true,
      }),
      control: {
        managed_transport: "claude_channel_bridge",
        device_id: null,
        attach_command: "longhouse claude --attach idle-claude-head",
      },
    },
    {
      head_origin_label: "cinder",
      started_origin_label: "cinder",
    },
  );

  const unmanagedCodex = makeTimelineCard(
    {
      id: "vpn-codex",
      thread_root_session_id: "thread-vpn-codex",
      thread_head_session_id: "thread-vpn-codex",
      provider: "codex",
      project: "demo-vpn",
      git_branch: "main",
      started_at: "2026-04-15T15:09:00Z",
      last_activity_at: "2026-04-15T16:09:00Z",
      timeline_anchor_at: "2026-04-15T16:09:00Z",
      user_messages: 18,
      assistant_messages: 18,
      tool_calls: 48,
      summary_title: "CLI-Driven Signed macOS VPN Tunnel Prototype",
      summary:
        "Implemented CLI mode in the native macOS app for terminal-based install, connect, disconnect, and status control of the Packet Tunnel VPN extension.",
      status: "working",
      runtime_source: "progress",
      confidence: "inferred",
      last_progress_at: "2026-04-15T16:09:00Z",
      display_phase: "Recent progress",
      runtime_facts: makeRuntimeFacts({
        control_path: "unmanaged",
        process_state: "running",
        host: {
          state: "online",
          last_seen_at: "2026-04-15T16:09:00Z",
          source: "machine_heartbeat",
        },
        process: {
          status: "observed",
          pid: 4321,
          process_start_time: "2026-04-15T15:09:00Z",
          observed_at: "2026-04-15T16:09:00Z",
          last_seen_at: "2026-04-15T16:09:00Z",
          source_mtime: "2026-04-15T16:09:00Z",
          source_path: "/Users/example/.codex/sessions/vpn-codex.jsonl",
          reason: null,
          source: "machine_process_scan",
        },
        activity: {
          last_transcript_at: "2026-04-15T16:09:00Z",
          last_runtime_signal_at: null,
          last_progress_at: "2026-04-15T16:09:00Z",
        },
        lifecycle: {
          state: "open",
          reason: "process_observed",
          observed_at: "2026-04-15T16:09:00Z",
        },
      }),
      origin_label: "cinder",
      home_label: null,
      capabilities: makeCapabilities(),
      control: null,
    },
    {
      head_origin_label: "cinder",
      started_origin_label: "cinder",
    },
  );

  const unmanagedClaude = makeTimelineCard(
    {
      id: "audit-claude-progress",
      thread_root_session_id: "thread-audit-claude-progress",
      thread_head_session_id: "thread-audit-claude-progress",
      provider: "claude",
      project: "project",
      git_branch: "main",
      started_at: "2026-04-15T15:08:00Z",
      last_activity_at: "2026-04-15T16:08:00Z",
      timeline_anchor_at: "2026-04-15T16:08:00Z",
      user_messages: 16,
      assistant_messages: 16,
      tool_calls: 41,
      summary_title: "Provider-Neutral Active Runtime Fixture",
      summary:
        "Keeps the same Active state visible on a Claude card so timeline QA catches provider-specific color or icon regressions.",
      status: "active",
      runtime_source: "progress",
      confidence: "inferred",
      last_progress_at: "2026-04-15T16:08:00Z",
      display_phase: "Recent progress",
      runtime_facts: makeRuntimeFacts({
        control_path: "unmanaged",
        process_state: "closed",
        activity: {
          last_transcript_at: "2026-04-15T16:08:00Z",
          last_runtime_signal_at: null,
          last_progress_at: "2026-04-15T16:08:00Z",
        },
        lifecycle: {
          state: "unknown",
          reason: null,
          observed_at: null,
        },
      }),
      origin_label: "cinder",
      home_label: null,
      capabilities: makeCapabilities(),
      control: null,
    },
    {
      head_origin_label: "cinder",
      started_origin_label: "cinder",
    },
  );

  const closedCodex = makeTimelineCard(
    {
      id: "closed-codex",
      thread_root_session_id: "thread-closed-codex",
      thread_head_session_id: "thread-closed-codex",
      provider: "codex",
      project: "zerg",
      git_branch: "main",
      started_at: "2026-04-15T13:30:00Z",
      ended_at: "2026-04-15T15:20:00Z",
      last_activity_at: "2026-04-15T15:20:00Z",
      timeline_anchor_at: "2026-04-15T15:20:00Z",
      user_messages: 6,
      assistant_messages: 6,
      tool_calls: 22,
      summary_title: "Closed Historical Session",
      summary:
        "Finalized archive import cleanup and closed the terminal process after verifying session history, summaries, and tool counts were durable.",
      status: "completed",
      terminal_state: "user_closed",
      presence_state: null,
      presence_updated_at: null,
      last_live_at: null,
      runtime_source: null,
      confidence: null,
      display_phase: null,
      runtime_facts: makeRuntimeFacts({
        control_path: "unmanaged",
        activity: {
          last_transcript_at: "2026-04-15T15:20:00Z",
          last_runtime_signal_at: null,
          last_progress_at: null,
        },
        lifecycle: {
          state: "closed",
          reason: "session_ended",
          observed_at: "2026-04-15T15:20:00Z",
        },
      }),
      origin_label: "cinder",
      home_label: null,
      capabilities: makeCapabilities(),
      control: null,
    },
    {
      head_origin_label: "cinder",
      started_origin_label: "cinder",
    },
  );

  const continuationDetail = makeSession({
    id: "continuation-detail",
    provider: "codex",
    project: "longhouse-mobile",
    git_branch: "feature/mobile-card-alignment-pass-with-very-long-branch-name",
    started_at: "2026-04-15T14:40:00Z",
    last_activity_at: "2026-04-15T15:54:00Z",
    timeline_anchor_at: "2026-04-15T15:54:00Z",
    user_messages: 9,
    assistant_messages: 9,
    tool_calls: 31,
    summary_title: "Mobile Timeline Card Structure Pass",
    summary:
      "Pulled identity, execution, and runtime affordances apart so the card can keep a stable rhythm under narrow widths before adding any visual polish.",
    status: "completed",
    thread_root_session_id: "thread-mobile-layout",
    thread_head_session_id: "continuation-head",
    thread_continuation_count: 3,
    origin_label: "MacBook Pro",
    home_label: "On this Mac",
    capabilities: makeCapabilities(),
  });
  const continuationHead = makeSession({
    id: "continuation-head",
    provider: "codex",
    project: "longhouse-mobile",
    git_branch: "feature/mobile-card-alignment-pass-with-very-long-branch-name",
    started_at: "2026-04-15T15:40:00Z",
    last_activity_at: "2026-04-15T16:04:00Z",
    timeline_anchor_at: "2026-04-15T16:04:00Z",
    user_messages: 14,
    assistant_messages: 14,
    tool_calls: 38,
    summary_title: "Current Writable Head",
    summary:
      "This is the newest writable continuation, left here to stress Head and Started badge wrapping with a longer branch name and a reattach capability pill.",
    transcript_preview: {
      event_id: 1002,
      text:
        "I have the mobile card fixture wired now; the provisional preview should stay clipped, readable, and distinct from the durable summary while the turn is still streaming.",
      event_origin: "live_provisional",
      timestamp: "2026-04-15T16:11:29Z",
      is_provisional: true,
      is_complete: false,
      content_cursor: "codex_bridge_live:continuation-head:fixture-thread:fixture-turn:18",
      is_stale: false,
      stale_reason: null,
    },
    status: "working",
    presence_state: "needs_user",
    presence_updated_at: "2026-04-15T16:04:00Z",
    last_live_at: "2026-04-15T16:04:00Z",
    runtime_source: "managed_local_transport",
    confidence: "live",
    display_phase: "Idle",
    runtime_facts: makeRuntimeFacts({
      control_path: "managed",
      host: {
        state: "unknown",
        last_seen_at: null,
        source: null,
      },
      activity: {
        last_transcript_at: null,
        last_runtime_signal_at: null,
        last_progress_at: null,
      },
      lifecycle: {
        state: "unknown",
        reason: null,
        observed_at: null,
      },
    }),
    thread_root_session_id: "thread-mobile-layout",
    thread_head_session_id: "continuation-head",
    thread_continuation_count: 3,
    origin_label: "Cloud",
    home_label: "Moved to cloud",
    capabilities: makeCapabilities({
      live_control_available: false,
      host_reattach_available: true,
      reply_to_live_session_available: false,
    }),
    control: {
      managed_transport: "codex_app_server",
      device_id: null,
      attach_command: "longhouse codex --attach continuation-head",
    },
  });
  const continuationCard = makeTimelineCard(
    {
      ...continuationDetail,
    },
    {
      thread_id: "thread-mobile-layout",
      timeline_anchor_at: "2026-04-15T16:04:00Z",
      head: continuationHead,
      continuation_count: 3,
      started_origin_label: "This machine",
      head_origin_label: "Cloud",
    },
  );

  const blockedGemini = makeTimelineCard(
    {
      id: "blocked-antigravity",
      thread_root_session_id: "thread-blocked-antigravity",
      thread_head_session_id: "thread-blocked-antigravity",
      provider: "antigravity",
      project: "photo-restore-lab",
      git_branch: "fix/approval-gate-and-pipeline-resume",
      started_at: "2026-04-15T14:55:00Z",
      last_activity_at: "2026-04-15T15:58:00Z",
      timeline_anchor_at: "2026-04-15T15:58:00Z",
      user_messages: 7,
      assistant_messages: 7,
      tool_calls: 16,
      summary_title: "Approval Gate Handling for Asset Pipeline",
      summary:
        "Agent is blocked waiting on a command approval path, which is useful for stressing the longest runtime phase labels in a narrow card.",
      status: "working",
      presence_state: "blocked",
      presence_tool: "write_stdin",
      active_tool: "write_stdin",
      presence_updated_at: "2026-04-15T15:58:00Z",
      last_live_at: "2026-04-15T15:58:00Z",
      runtime_source: "managed_local_transport",
      confidence: "live",
      display_phase: "Blocked on write_stdin",
      runtime_facts: makeRuntimeFacts({
        control_path: "managed",
        host: {
          state: "online",
          last_seen_at: "2026-04-15T15:58:00Z",
          source: "machine_heartbeat",
        },
        phase: {
          kind: "blocked",
          tool: "write_stdin",
          source: "managed_local_transport",
          observed_at: "2026-04-15T15:58:00Z",
          expires_at: "2026-04-15T16:13:00Z",
        },
        activity: {
          last_transcript_at: "2026-04-15T15:58:00Z",
          last_runtime_signal_at: "2026-04-15T15:58:00Z",
          last_progress_at: null,
        },
        lifecycle: {
          state: "open",
          reason: "phase_observed",
          observed_at: "2026-04-15T15:58:00Z",
        },
      }),
      origin_label: "studio",
      home_label: "On this Mac",
      capabilities: makeCapabilities({
        live_control_available: true,
        host_reattach_available: true,
        reply_to_live_session_available: true,
      }),
      control: {
        managed_transport: "codex_app_server",
        device_id: null,
        attach_command: "longhouse agy --attach blocked-antigravity",
      },
    },
    {
      head_origin_label: "studio",
      started_origin_label: "studio",
    },
  );

  // Open Console sessions with unread results stay in Open with an inline
  // unread indicator and a Done checkmark until the user marks them Done.
  const stampUnread = (session: AgentSession, outcome: string, resultAt: string): AgentSession => ({
    ...session,
    session_state: withServedSignal({
      ...session.session_state,
      mode: "console",
      working_set: "open",
      unread: true,
      last_result_at: resultAt,
      last_result_outcome: outcome,
      done_at: null,
      presentation: {
        ...session.session_state.presentation,
        primary:
          outcome === "failed"
            ? { key: "ended", label: "Run failed", tone: "blocked", observed_at: resultAt }
            : { key: "idle", label: "Idle", tone: "idle", observed_at: resultAt },
      },
    }),
  });
  const unreadBase = makeTimelineCard(
    {
      id: "unread-console-head",
      thread_root_session_id: "thread-unread-console",
      thread_head_session_id: "thread-unread-console",
      provider: "claude",
      project: "zerg",
      git_branch: "main",
      started_at: "2026-04-15T15:40:00Z",
      last_activity_at: "2026-04-15T16:05:00Z",
      timeline_anchor_at: "2026-04-15T16:05:00Z",
      user_messages: 1,
      assistant_messages: 4,
      tool_calls: 9,
      summary_title: "Nightly dependency audit",
      anchor_title: "Nightly dependency audit",
      timeline_title: "Nightly dependency audit",
      summary: "Audited outdated dependencies and drafted the upgrade plan.",
      // Pasted the way Claude Code wraps a paste: the row must say "[pasted] …".
      first_user_message:
        '"""\n<pasted_content id="4b1e">\nAudit our outdated dependencies and draft an upgrade plan.\n</pasted_content id="4b1e">',
      origin_label: "cinder",
      home_label: "On this Mac",
    },
    { head_origin_label: "cinder", started_origin_label: "cinder" },
  );
  const unreadConsole: TimelineSessionCard = {
    ...unreadBase,
    head: stampUnread(unreadBase.head, "completed", "2026-04-15T16:05:00Z"),
  };
  const unreadFailedBase = makeTimelineCard(
    {
      id: "unread-console-failed",
      thread_root_session_id: "thread-unread-console-failed",
      thread_head_session_id: "thread-unread-console-failed",
      provider: "codex",
      project: "demo-vpn",
      git_branch: "main",
      started_at: "2026-04-15T14:10:00Z",
      last_activity_at: "2026-04-15T15:32:00Z",
      timeline_anchor_at: "2026-04-15T15:32:00Z",
      user_messages: 1,
      assistant_messages: 2,
      tool_calls: 3,
      summary_title: "Rotate VPN certificates",
      anchor_title: "Rotate VPN certificates",
      timeline_title: "Rotate VPN certificates",
      summary: "Certificate rotation failed on the second peer.",
      first_user_message: "Rotate the VPN certificates on both peers.",
      origin_label: "studio",
      home_label: "studio",
    },
    { head_origin_label: "studio", started_origin_label: "studio" },
  );
  const unreadConsoleFailed: TimelineSessionCard = {
    ...unreadFailedBase,
    head: stampUnread(unreadFailedBase.head, "failed", "2026-04-15T15:32:00Z"),
  };

  // Approval age is deliberately old while canonical session activity is fresh.
  // This row must say "Updated 1m ago", not the approval's March 20 date.
  const oldApprovalBase = makeSession();
  const oldCursorApproval = makeTimelineCard({
    id: "old-cursor-approval",
    thread_root_session_id: "old-cursor-approval",
    thread_head_session_id: "old-cursor-approval",
    provider: "cursor",
    started_at: "2026-03-20T12:00:00Z",
    last_activity_at: "2026-04-15T16:10:00Z",
    timeline_anchor_at: "2026-04-15T16:11:00Z",
    anchor_title: "Cursor approval with newer transcript activity",
    timeline_title: "Cursor approval with newer transcript activity",
    summary: "Approval opened March 20; session activity advanced to April 15.",
    session_state: {
      ...oldApprovalBase.session_state,
      working_set: "open",
      pending_interaction: {
        id: "old-cursor-approval-request",
        kind: "approval",
        opened_at: "2026-03-20T12:00:00Z",
        can_respond: false,
      },
      presentation: {
        ...oldApprovalBase.session_state.presentation,
        primary: {
          key: "needs_approval",
          label: "Needs approval",
          tone: "blocked",
          observed_at: "2026-03-20T12:00:00Z",
        },
      },
    },
  });

  const sessions = [
    oldCursorApproval,
    liveCodex,
    closedCodex,
    idleClaude,
    unreadConsole,
    unreadConsoleFailed,
    unmanagedCodex,
    unmanagedClaude,
    continuationCard,
    blockedGemini,
  ];

  return {
    sessions: {
      sessions,
      total: sessions.length,
      has_real_sessions: true,
      coverage: {
        indexed_sessions: 8,
        expected_sessions: 10,
        complete: false,
        lagging_sessions: 2,
      },
      history_imports: [
        {
          device_id: "device-cinder",
          history_import: {
            state: "importing",
            progress: {
              providers: [
                {
                  unit: "bytes",
                  observed_units: 800,
                  acknowledged_units: 344,
                  exact_total: true,
                  inventory_coverage_complete: true,
                },
              ],
            },
          },
        },
      ],
    },
    filters: {
      projects: ["zerg", "demo-vpn", "project", "longhouse-mobile", "photo-restore-lab"],
      providers: ["claude", "codex", "cursor", "antigravity"],
      machines: ["cinder", "studio", "This machine", "Cloud"],
    },
  };
}
