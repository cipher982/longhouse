import { withServedSignal } from "./timelineCardStress";
import { servedCallText } from "./servedCallText";
export const SESSION_DETAIL_STRESS_SESSION_ID = "session-detail-stress";
export const SESSION_DETAIL_STRESS_NOW = "2026-04-15T16:12:00Z";

const ROOT_SESSION_ID = "session-detail-root";

// [hour, minute] pairs for the background-job wait polls below, spread over
// the last ~28 minutes before SESSION_DETAIL_STRESS_NOW (16:12:00).
const WAIT_POLL_TIMES: Array<[string, string]> = [
  ["15", "44"],
  ["15", "49"],
  ["15", "54"],
  ["15", "59"],
  ["16", "04"],
  ["16", "09"],
];

type JsonObject = Record<string, unknown>;

type AgentSession = {
  [key: string]: unknown;
  id: string;
  provider: string;
  project: string | null;
  started_at: string;
  ended_at: string | null;
  last_activity_at: string | null;
  thread_root_session_id: string;
  thread_head_session_id: string;
  user_messages: number;
  assistant_messages: number;
  tool_calls: number;
  summary_title: string | null;
  summary: string | null;
  control?: JsonObject | null;
  capabilities?: JsonObject | null;
};

type AgentEvent = {
  id: number;
  role: string;
  content_text: string | null;
  interaction_kind?: string | null;
  turn_end?: {
    duration_ms: number;
    ended_at: string;
    message_count?: number | null;
    outcome?: "completed" | "aborted";
  } | null;
  tool_name: string | null;
  tool_input_json: unknown;
  tool_output_text: string | null;
  tool_call_id: string | null;
  tool_call_state?: "running" | "completed" | "dropped" | null;
  tool_presentation?: JsonObject | null;
  compaction?: JsonObject | null;
  timestamp: string;
  in_active_context?: boolean;
  branch_id?: number | null;
  is_head_branch?: boolean;
  media_refs?: Array<{
    sha256: string;
    media_state: string;
    mime_type?: string | null;
    byte_size?: number | null;
    blob_url: string;
    thumb_url?: string | null;
    width?: number | null;
    height?: number | null;
    source_path?: string | null;
    source_offset?: number | null;
    json_pointer?: string | null;
    original_kind: string;
  }>;
};

type AgentSessionProjectionItem = {
  kind: "event" | "seam";
  session_id: string;
  timestamp: string;
  event?: AgentEvent | null;
  continued_from_session_id?: string | null;
  continuation_kind?: string | null;
  origin_label?: string | null;
  parent_origin_label?: string | null;
  parent_continuation_kind?: string | null;
  branched_from_event_id?: number | null;
};

type AgentSessionProjectionResponse = {
  root_session_id: string;
  focus_session_id: string;
  head_session_id: string;
  path_session_ids: string[];
  items: AgentSessionProjectionItem[];
  total: number;
  page_offset?: number;
  branch_mode?: "head" | "all";
  abandoned_events?: number;
};

type AgentSessionThreadResponse = {
  root_session_id: string;
  head_session_id: string;
  sessions: AgentSession[];
};

type AgentSessionWorkspaceResponse = {
  session: AgentSession;
  thread: AgentSessionThreadResponse;
  projection: AgentSessionProjectionResponse;
};

export const SESSION_WAKE_ORIGIN_INPUT_RECEIPTS = [
  {
    id: 9004,
    live_input_id: "wake-origin-input",
    client_request_id: "wake:invocation-route-1:1",
    text: "Background task finished: the branch is ready",
    intent: "auto",
    status: "delivered",
    delivery_status: "delivered",
    attachments: [],
    turn: {
      turn_id: "wake-origin-turn",
      receipt_id: "wake-origin-input",
      run_id: "wake-origin-run",
      state: "active",
      origin: "wake",
      is_fresh: true,
    },
    created_at: "2026-04-15T16:11:55Z",
  },
] as const;

type AgentSessionTurnsListResponse = {
  turns: JsonObject[];
  total: number;
};

// Canonical session_state facts (catalogd projection shape). The workspace
// route reads these — a session without them crashes SessionDetailPage.
function makeSessionState(overrides: JsonObject = {}): JsonObject {
  const now = SESSION_DETAIL_STRESS_NOW;
  const available = { state: "available" };
  const notApplicable = { state: "unavailable", reason: "not_applicable" };
  return withServedSignal({
    state_contract_version: 2,
    presentation_policy_version: 2,
    mode: "helm",
    disposition: { state: "open", closed_at: null, close_reason: null },
    run: { lifecycle: "running", started_at: "2026-04-15T15:15:00Z", ended_at: null },
    // Every consumer that asks "is this session live?" -- the runtime strip's
    // `openSession`, the composer's tone ladder -- keys off this tier. Leaving
    // it out rendered every session-detail capture in the closed-tier quiet
    // branch, which is why no frame could show a working or unknown tone.
    working_set: "open",
    activity: {
      state: "executing",
      raw_kind: "running",
      tool: "exec_command",
      source: "managed_local_transport",
      observed_at: now,
      valid_until: "2026-04-15T16:26:35Z",
    },
    delegation: {
      state: "pending",
      count: 3,
      kinds: { subagent: 2, shell: 1 },
      source: "claude_hook",
      observed_at: now,
      valid_until: "2026-04-15T16:26:35Z",
      items: [
        {
          id: "detail-task-plan",
          kind: "subagent",
          status: "running",
          description: "Plan the reconnect evidence",
          first_observed_at: "2026-04-15T15:46:00Z",
          started_at: "2026-04-15T15:47:00Z",
          last_activity_at: "2026-04-15T16:11:30Z",
          session_id: "session-detail-child-plan",
          tool_calls: 12,
          assistant_messages: 4,
          user_messages: 1,
          registered_at: "2026-04-15T15:46:00Z",
          native_progress: {
            observed_at: "2026-04-15T16:11:35Z",
            status: "running",
            current_tool: "Read",
            last_intent: "Inspect reconnect evidence",
            // Served: the intent, else the tool's status phrase.
            step_label: "Inspect reconnect evidence",
            tool_count: 14,
            requests: 6,
            tokens: 4200,
            duration_ms: 8000,
          },
        },
        {
          id: "detail-task-check",
          kind: "subagent",
          status: "running",
          description: "Check child-only transcript delivery",
          first_observed_at: "2026-04-15T15:48:00Z",
          started_at: "2026-04-15T15:48:10Z",
          last_activity_at: "2026-04-15T16:11:45Z",
          session_id: "session-detail-child-check",
          tool_calls: 24,
          assistant_messages: 6,
          user_messages: 1,
        },
        {
          id: "detail-task-command",
          kind: "shell",
          status: "running",
          description: "Collect runtime headers",
          first_observed_at: "2026-04-15T15:49:00Z",
          started_at: null,
          last_activity_at: null,
          session_id: null,
          tool_calls: null,
          assistant_messages: null,
          user_messages: null,
        },
      ],
      recent_items: [{
        id: "detail-finished-command",
        kind: "shell",
        status: "failed",
        description: "Completed provider command",
        registered_at: "2026-04-15T16:10:00Z",
        ended_at: "2026-04-15T16:11:50Z",
      }],
    },
    control: {
      ownership: "owned",
      connection: "connected",
      actions: {
        send_input: available,
        interrupt: available,
        terminate: available,
        reattach: notApplicable,
        resume: notApplicable,
        start_turn: notApplicable,
        branch: notApplicable,
      },
    },
    // The served turn: its start (the last user message in the fixture) and
    // the one call still running at the transcript's tail, which the composer
    // leads with.
    turn: {
      started_at: "2026-04-15T15:22:00Z",
      active_call_count: 1,
      lead_call: {
        tool_call_id: "tail-running-1",
        tool: "exec_command",
        status: "Running a command",
        headline: "Recapturing every session-detail viewport now that the density and trace-line changes are in place",
        started_at: "2026-04-15T16:11:35Z",
      },
    },
    pending_interaction: null,
    transcript: { convergence: "current", searchable: true, live_observation: false },
    host: { state: "online", observed_at: now },
    presentation: {
      // What session_state_contract._primary mints for an executing
      // exec_command; clients show it verbatim.
      primary: { key: "executing", label: "Running a command", tone: "running", observed_at: now },
      access: { key: "live_control", label: "Live control", tone: "live", observed_at: now },
      transcript: null,
    },
    ...overrides,
  });
}

function makeSession(overrides: Partial<AgentSession> = {}): AgentSession {
  const now = SESSION_DETAIL_STRESS_NOW;
  const session: AgentSession = {
    session_state: makeSessionState(),
    id: "session-detail-base",
    provider: "codex",
    project: "zerg",
    device_id: "device-cinder",
    environment: "development",
    cwd: "/Users/example/git/zerg",
    git_repo: "https://github.com/cipher982/longhouse.git",
    git_branch: "main",
    started_at: "2026-04-15T15:00:00Z",
    ended_at: null,
    last_activity_at: now,
    timeline_anchor_at: now,
    runtime_phase: null,
    phase_started_at: null,
    last_progress_at: now,
    runtime_source: null,
    terminal_state: null,
    runtime_version: 1,
    status: "working",
    presence_state: null,
    presence_tool: null,
    presence_updated_at: null,
    last_live_at: null,
    display_phase: null,
    active_tool: null,
    confidence: null,
    runtime_display: null,
    runtime_facts: null,
    timeline_card: null,
    user_messages: 0,
    assistant_messages: 0,
    tool_calls: 0,
    summary: null,
    summary_title: "Session",
    first_user_message: null,
    match_event_id: null,
    match_snippet: null,
    match_role: null,
    match_score: null,
    thread_root_session_id: ROOT_SESSION_ID,
    thread_head_session_id: SESSION_DETAIL_STRESS_SESSION_ID,
    thread_continuation_count: 1,
    continued_from_session_id: null,
    continuation_kind: null,
    origin_label: "cinder",
    home_label: "On this Mac",
    branched_from_event_id: null,
    is_writable_head: true,
    control: null,
    capabilities: {
      live_control_available: false,
      host_reattach_available: false,
      reply_to_live_session_available: false,
      attach_images: true,
    },
    ...overrides,
  };
  // A real server always serves timeline_title; clients render it verbatim.
  return { ...session, timeline_title: session.timeline_title ?? session.summary_title ?? "Session" };
}

export function makeEvent(
  id: number,
  role: string,
  timestamp: string,
  overrides: Partial<AgentEvent> = {},
): AgentEvent {
  // A real server serves every call's text; carry it like the API does.
  const served = role === "assistant" && overrides.tool_name && overrides.tool_intent === undefined
    ? servedCallText(overrides.tool_name, overrides.tool_input_json)
    : {};
  return {
    id,
    role,
    content_text: null,
    tool_name: null,
    tool_input_json: null,
    tool_output_text: null,
    tool_call_id: null,
    timestamp,
    in_active_context: true,
    branch_id: null,
    is_head_branch: true,
    ...served,
    ...overrides,
  };
}

export function projectionEvent(event: AgentEvent, sessionId: string): AgentSessionProjectionItem {
  return {
    kind: "event",
    session_id: sessionId,
    timestamp: event.timestamp,
    event,
  };
}

function toolOutput(exitCode: number, wallTime: string, output: string): string {
  return [
    "Chunk ID: fixture",
    `Wall time: ${wallTime} seconds`,
    `Process exited with code ${exitCode}`,
    "Original token count: 412",
    "Output:",
    output,
  ].join("\n");
}

function codexWaitPresentation(sessionId: number): JsonObject {
  return {
    version: 1,
    disposition: "parsed",
    tool_name: "write_stdin",
    source_tool_name: "exec",
    execution_method: "exec",
    label: "Wait",
    icon: "…",
    color: "tertiary",
    tier: "noise",
    aggregate: "wait",
    mcp_namespace: null,
    tool_input_json: { session_id: sessionId, chars: "", yield_time_ms: 30000 },
    rule_id: "codex:exec:single-child:v1",
    wrapper_recedes: true,
    children: [],
  };
}

/** A shell call the client recognizes and names in a grouped-run summary
 * (formatActivitySummary's "run" category) — e.g. three of these with the
 * same key/label collapse to "Ran manual-app ×3" in an activity group. */
function namedRunPresentation(key: string, label: string): JsonObject {
  return {
    version: 1,
    disposition: "parsed",
    tool_name: "exec_command",
    source_tool_name: "exec",
    execution_method: "exec",
    label,
    icon: "$",
    color: "tertiary",
    tier: "noise",
    aggregate: "run",
    mcp_namespace: null,
    tool_input_json: {},
    rule_id: "fixture:named-run:v1",
    wrapper_recedes: false,
    children: [],
    shell_summary: {
      version: 1,
      confidence: "syntactic",
      operations: [{ key, label, executable: label.split(" ")[0], subcommands: [], count: 1 }],
      candidate_count: 1,
      truncated: false,
      dynamic: false,
      parse_error: null,
      parser_id: "fixture",
      shape_registry_version: 1,
    },
  };
}

const MEDIA_REF_FIXTURE_IMAGE =
  "data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='360'%20height='220'%20viewBox='0%200%20360%20220'%3E%3Crect%20width='360'%20height='220'%20fill='%23120f0c'/%3E%3Crect%20x='26'%20y='26'%20width='308'%20height='168'%20rx='12'%20fill='%23231a12'%20stroke='%23d4b87a'%20stroke-width='3'/%3E%3Ccircle%20cx='82'%20cy='82'%20r='22'%20fill='%23cc9054'/%3E%3Crect%20x='124'%20y='64'%20width='154'%20height='16'%20rx='4'%20fill='%23f5dfb2'/%3E%3Crect%20x='124'%20y='94'%20width='112'%20height='12'%20rx='4'%20fill='%239e7c5a'/%3E%3Cpath%20d='M42%20170%20l72-58%2054%2040%2045-34%20105%2052z'%20fill='%233b705f'/%3E%3C/svg%3E";

/** The full payload set one session-detail fixture has to serve. */
export type SessionDetailFixture = {
  /** The transcripts of the session's workers, by session id. */
  workerTranscripts?: Record<string, AgentSessionProjectionItem[]>;
  session: AgentSession;
  thread: AgentSessionThreadResponse;
  projection: AgentSessionProjectionResponse;
  workspace: AgentSessionWorkspaceResponse;
  turns: AgentSessionTurnsListResponse;
  subagents?: JsonObject[];
};

export function buildSessionDetailStressFixture(): SessionDetailFixture {
  const rootSession = makeSession({
    id: ROOT_SESSION_ID,
    session_state: makeSessionState({
      disposition: { state: "closed", closed_at: "2026-04-15T15:14:30Z", close_reason: "user_closed" },
      run: { lifecycle: "ended", started_at: "2026-04-15T14:42:00Z", ended_at: "2026-04-15T15:14:30Z" },
      activity: { state: "quiescent", raw_kind: null, tool: null, observed_at: "2026-04-15T15:14:30Z", valid_until: null },
      control: {
        ownership: "unowned",
        connection: "not_applicable",
        actions: {
          send_input: { state: "unavailable", reason: "closed" },
          interrupt: { state: "unavailable", reason: "closed" },
          terminate: { state: "unavailable", reason: "closed" },
          reattach: { state: "unavailable", reason: "closed" },
          resume: { state: "unavailable", reason: "closed" },
          start_turn: { state: "unavailable", reason: "closed" },
          branch: { state: "unavailable", reason: "closed" },
        },
      },
      presentation: {
        primary: { key: "closed", label: "Closed", tone: "closed", observed_at: "2026-04-15T15:14:30Z" },
        access: { key: "observe_only", label: "Observe only", tone: "observe", observed_at: null },
        transcript: null,
      },
    }),
    started_at: "2026-04-15T14:42:00Z",
    ended_at: "2026-04-15T15:14:30Z",
    last_activity_at: "2026-04-15T15:14:30Z",
    timeline_anchor_at: "2026-04-15T15:14:30Z",
    status: "completed",
    presence_state: null,
    presence_tool: null,
    presence_updated_at: null,
    last_live_at: null,
    display_phase: null,
    runtime_source: null,
    confidence: null,
    runtime_display: {
      truth_tier: "none",
      signal_tier: "none",
      state: null,
      tone: "inactive",
      headline: "Closed",
      detail: null,
      phase_label: "Closed",
      compact_tool_label: null,
      is_live: false,
      is_executing: false,
      needs_attention: false,
      is_idle: false,
      is_managed_local_truth: false,
      has_signal: false,
      control_path: "managed",
      activity_recency: "stale",
      lifecycle: "closed",
      host_state: "online",
      terminal_reason: "provider_signal",
    },
    runtime_facts: {
      control_path: "managed",
      host: {
        state: "online",
        last_seen_at: "2026-04-15T15:14:30Z",
        source: "machine_heartbeat",
      },
      process: {
        status: "not_observed",
        pid: null,
        process_start_time: null,
        observed_at: "2026-04-15T15:14:30Z",
        last_seen_at: null,
        source_mtime: null,
        source_path: null,
        reason: "provider_signal",
        source: "runtime_event",
      },
      phase: {
        kind: null,
        tool: null,
        source: null,
        observed_at: null,
        expires_at: null,
      },
      activity: {
        last_transcript_at: "2026-04-15T15:14:30Z",
        last_runtime_signal_at: "2026-04-15T15:14:30Z",
        last_progress_at: null,
      },
      lifecycle: {
        state: "closed",
        reason: "provider_signal",
        observed_at: "2026-04-15T15:14:30Z",
      },
    },
    user_messages: 4,
    assistant_messages: 5,
    tool_calls: 7,
    summary_title: "Session Page Density Direction",
    summary:
      "Explored a denser session layout and identified the need for a deterministic session-detail QA fixture before doing more visual iteration.",
    recap: {
      text: "Workshopped a denser session layout and pinned the QA fixture. Next: capture the timeline pane and compare against the phone.",
      at: "2026-04-15T15:20:00Z",
    },
    usage_latest: {
      model: "claude-opus-5",
      effort: "high",
      context_tokens: 501_447,
      output_tokens: 177,
      thinking_tokens: 0,
      at: "2026-04-15T14:44:20Z",
      label: "opus 5 · high · 501k ctx",
    },
    first_user_message: "Let's workshop the session page layout.",
    thread_root_session_id: ROOT_SESSION_ID,
    thread_head_session_id: SESSION_DETAIL_STRESS_SESSION_ID,
    thread_continuation_count: 2,
    is_writable_head: false,
    control: null,
    capabilities: {
      live_control_available: false,
      host_reattach_available: false,
      reply_to_live_session_available: false,
      display_label: "Read only",
      display_tone: "neutral",
    },
  });

  const session = makeSession({
    id: SESSION_DETAIL_STRESS_SESSION_ID,
    provider: "codex",
    project: "zerg",
    environment: "development",
    cwd: "/Users/example/git/zerg",
    git_repo: "https://github.com/cipher982/longhouse.git",
    git_branch: "ui/session-workbench-density-prototype",
    started_at: "2026-04-15T15:15:00Z",
    ended_at: null,
    last_activity_at: "2026-04-15T16:11:35Z",
    timeline_anchor_at: "2026-04-15T16:11:35Z",
    status: "working",
    presence_state: "running",
    presence_tool: "exec_command",
    presence_updated_at: "2026-04-15T16:11:35Z",
    last_live_at: "2026-04-15T16:11:35Z",
    display_phase: "Running Shell",
    active_tool: "exec_command",
    runtime_source: "managed_local_transport",
    confidence: "live",
    runtime_display: {
      truth_tier: "managed-local",
      signal_tier: "phase_signal",
      state: "running",
      tone: "running",
      headline: "Running Shell",
      detail: "Running exec_command",
      phase_label: "Running Shell",
      compact_tool_label: "shell",
      is_live: true,
      is_executing: true,
      needs_attention: false,
      is_idle: false,
      is_managed_local_truth: true,
      has_signal: true,
      control_path: "managed",
      activity_recency: "live",
      lifecycle: "open",
      host_state: "online",
      terminal_reason: null,
    },
    runtime_facts: {
      control_path: "managed",
      host: {
        state: "online",
        last_seen_at: "2026-04-15T16:11:35Z",
        source: "machine_heartbeat",
      },
      process: {
        status: "observed",
        pid: 74465,
        process_start_time: "2026-04-15T15:15:00Z",
        observed_at: "2026-04-15T16:11:35Z",
        last_seen_at: "2026-04-15T16:11:35Z",
        source_mtime: "2026-04-15T16:11:35Z",
        source_path: "/Users/example/.codex/sessions/session-detail-stress.jsonl",
        reason: null,
        source: "managed_local_transport",
      },
      phase: {
        kind: "running",
        tool: "exec_command",
        source: "managed_local_transport",
        observed_at: "2026-04-15T16:11:35Z",
        expires_at: "2026-04-15T16:26:35Z",
      },
      activity: {
        last_transcript_at: "2026-04-15T16:11:35Z",
        last_runtime_signal_at: "2026-04-15T16:11:35Z",
        last_progress_at: "2026-04-15T16:11:35Z",
      },
      lifecycle: {
        state: "open",
        reason: "phase_observed",
        observed_at: "2026-04-15T16:11:35Z",
      },
    },
    user_messages: 7,
    assistant_messages: 8,
    tool_calls: 14,
    summary_title: "UI Workbench Fixture for Session Detail",
    recap: {
      text: "Workshopped a denser session layout and pinned the QA fixture. Next: capture the timeline pane and compare against the phone.",
      at: "2026-04-15T15:30:00Z",
    },
    checklist: {
      items: [
        { id: "1", title: "Kill livelocked git fetch and re-measure watts", status: "completed" },
        { id: "2", title: "Sample Warp and check if upstream bug", status: "in_progress" },
        { id: "3", title: "Profile Zeta VPN Native CPU drain", status: "completed" },
        { id: "4", title: "Gate Kopia broad backup on battery power", status: "in_progress" },
        { id: "5", title: "Check Low Power Mode setting on battery", status: "pending" },
      ],
      counts: { total: 5, done: 2, in_progress: 2 },
      current_title: "Sample Warp and check if upstream bug",
      updated_at: "2026-04-15T15:30:00Z",
      provider_tool: "update_steps",
      state: "active",
    },
    usage_latest: {
      model: "gpt-5.6-luna",
      effort: "xhigh",
      context_tokens: 25_210,
      context_window: 258_400,
      output_tokens: 210,
      thinking_tokens: 90,
      at: "2026-04-15T15:22:34Z",
      label: "gpt 5.6 luna · xhigh · 25k/258k ctx",
    },
    summary:
      "Fixture-backed session detail capture with branch seam, dense transcript rows, completed tools, a failing command, and one currently running shell command.",
    first_user_message:
      "The session page is too dull and wastes too much space. Let's workshop a denser layout.",
    thread_root_session_id: ROOT_SESSION_ID,
    thread_head_session_id: SESSION_DETAIL_STRESS_SESSION_ID,
    thread_continuation_count: 2,
    continued_from_session_id: ROOT_SESSION_ID,
    continuation_kind: "local",
    origin_label: "cinder",
    home_label: "On this Mac",
    branched_from_event_id: 104,
    is_writable_head: true,
    control: {
      managed_transport: "codex_app_server",
      device_id: "cinder",
      attach_command: `longhouse codex --attach ${SESSION_DETAIL_STRESS_SESSION_ID}`,
    },
    capabilities: {
      live_control_available: true,
      host_reattach_available: true,
      reply_to_live_session_available: true,
      can_follow_up: true,
      attach_images: true,
      can_steer_active_turn: true,
      display_label: "Live on cinder",
      display_detail: "Managed local Codex control path",
      display_tone: "success",
    },
  });

  const rootEvents: AgentEvent[] = [
    makeEvent(101, "user", "2026-04-15T14:43:00Z", {
      content_text:
        "The transcript page feels like a document viewer. What layouts could make this feel more like a power-user command surface?",
    }),
    makeEvent(102, "assistant", "2026-04-15T14:44:20Z", {
      content_text:
        "The strongest direction is a dense workbench: compact turn blocks, fixed runtime strip, keyboardable filters, and a mode that jumps between user prompts.",
      // A turn the user stopped: Codex still reports how long it ran.
      turn_end: { duration_ms: 3_729_000, ended_at: "2026-04-15T14:44:21Z", message_count: 42, outcome: "aborted" },
    }),
    makeEvent(103, "assistant", "2026-04-15T14:45:10Z", {
      tool_name: "exec_command",
      // The provider's own one-line intent; the row title comes from this.
      tool_input_json: {
        cmd: "rg -n \"session-workspace|timeline-pane\" web/src",
        i: "Locating the timeline pane entry point",
      },
      tool_call_id: "root-tool-1",
    }),
    makeEvent(104, "tool", "2026-04-15T14:45:11Z", {
      tool_name: "exec_command",
      tool_output_text: toolOutput(
        0,
        "1.1",
        [
          "web/src/pages/SessionDetailPage.tsx:24:import { SessionRuntimeStrip }",
          "web/src/components/session-workspace/TimelinePane.tsx:587:export function TimelinePane",
          "web/src/components/session-workspace/TimelinePane.tsx:1401:  const rows = filteredItems.map((item) => {",
          "web/src/components/session-workspace/TimelinePane.tsx:1443:    if (item.kind === \"activity_group\") {",
          "web/src/lib/sessionWorkspace/timelineModel.ts:629:export function buildTimelineModel(",
          "web/src/styles/session-workspace.css:1943:.tl-detail {",
          "web/src/styles/session-workspace.css:2306:@media (max-width: 720px) { .tl-detail { max-height: none; } }",
        ].join("\n"),
      ),
      tool_call_id: "root-tool-1",
    }),
  ];

  const headEvents: AgentEvent[] = [
    makeEvent(201, "user", "2026-04-15T15:16:00Z", {
      content_text:
        "Yes, I agree on the path. But we need fast mockup iteration so we are not editing, deploying, and manually reviewing every idea.",
    }),
    makeEvent(202, "assistant", "2026-04-15T15:16:40Z", {
      content_text:
        "I am going to add a session-detail capture fixture first. That gives us a stable layout lab before we start changing the real page.\n\n" +
        // Agents link local files in several spellings; none open from a browser.
        "The plan is in [capture_plan.md](file:///Users/alice/.gemini/antigravity-cli/brain/0f1e2d3c-4b5a-4968-8778-a6b5c4d3e2f1/capture_plan.md), " +
        "the entry is [ui-capture.ts](/Users/alice/git/longhouse/scripts/ui-capture.ts:42), and see [docs/QA.md](docs/QA.md#L10-L20) or https://example.com/qa.",
    }),
    makeEvent(203, "assistant", "2026-04-15T15:17:02Z", {
      tool_name: "exec_command",
      tool_input_json: { cmd: "git status --short --branch" },
      tool_call_id: "head-tool-1",
    }),
    makeEvent(204, "tool", "2026-04-15T15:17:03Z", {
      tool_name: "exec_command",
      tool_output_text: toolOutput(0, "0.8", "## ui-qa-cleanup...origin/main [ahead 1]"),
      tool_call_id: "head-tool-1",
    }),
    makeEvent(205, "assistant", "2026-04-15T15:17:34Z", {
      tool_name: "exec_command",
      tool_input_json: {
        cmd: "sed -n '1,260p' scripts/ui-capture.ts",
      },
      tool_call_id: "head-tool-2",
    }),
    makeEvent(206, "tool", "2026-04-15T15:17:35Z", {
      tool_name: "exec_command",
      tool_output_text: toolOutput(
        0,
        "1.2",
        "const PAGE_DEFINITIONS = {\n  timeline: { path: \"/timeline\" },\n  machines: { path: \"/machines\" },\n};",
      ),
      tool_call_id: "head-tool-2",
    }),
    // Model reasoning, served as interaction_kind=provider_reasoning with the
    // engine's projection prefix (web/src/features/session/ReasoningRow.tsx).
    makeEvent(2068, "system", "2026-04-15T15:18:05Z", {
      interaction_kind: "provider_reasoning",
      content_text:
        "Thinking:\nThe capture harness renders the session-detail page from this fixture, so the frame I look at has to carry the reasoning row and the tool intent. Add both to the head lane rather than a new scene, then re-capture and read the PNG.",
    }),
    makeEvent(207, "assistant", "2026-04-15T15:18:15Z", {
      tool_name: "apply_patch",
      tool_input_json: {
        file_path: "scripts/ui-capture.ts",
        description: "Add session-detail page and mock scene routing.",
      },
      tool_call_id: "head-tool-3",
    }),
    makeEvent(208, "tool", "2026-04-15T15:18:17Z", {
      tool_name: "apply_patch",
      tool_output_text: "Success. Updated the following files:\nM scripts/ui-capture.ts",
      tool_call_id: "head-tool-3",
    }),
    // Real `old_string`/`new_string` shape so the collapsed row can show a diff
    // stat and the expanded row a diff.
    makeEvent(2071, "assistant", "2026-04-15T15:18:40Z", {
      tool_name: "Edit",
      tool_input_json: {
        file_path: "web/src/lib/sessionWorkspace/timelineModel.ts",
        old_string:
          "  const visible = operations.slice(0, 2).map((operation) =>\n" +
          "    operation.count > 1 ? `${operation.label} x${operation.count}` : operation.label,\n" +
          "  );",
        new_string:
          "  const visibleOperations = operations.length > 2\n" +
          "    ? [operations[0], operations[operations.length - 1]]\n" +
          "    : operations;\n" +
          "  const visible = visibleOperations.map((operation) =>\n" +
          "    operation.count > 1 ? `${operation.label} x${operation.count}` : operation.label,\n" +
          "  );",
      },
      tool_call_id: "head-tool-edit",
    }),
    makeEvent(2072, "tool", "2026-04-15T15:18:41Z", {
      tool_name: "Edit",
      tool_output_text: "Applied 1 edit to timelineModel.ts",
      tool_call_id: "head-tool-edit",
    }),
    makeEvent(209, "assistant", "2026-04-15T15:19:00Z", {
      content_text:
        "The first cut is wired. I am checking it with the capture harness now, then I will look at the screenshot for density and obvious layout waste.",
      media_refs: [
        {
          sha256: "4f0c5ef9b2d44d589a8cb6fd1f20b9ccdfc1855d2f680663187c3f67f4f7a5b8",
          media_state: "present",
          mime_type: "image/svg+xml",
          byte_size: 512,
          blob_url: MEDIA_REF_FIXTURE_IMAGE,
          thumb_url: MEDIA_REF_FIXTURE_IMAGE,
          width: 360,
          height: 220,
          source_path: "/Users/example/.codex/sessions/session-detail-stress.jsonl",
          source_offset: 209,
          json_pointer: "/message/content/0/image",
          original_kind: "ui_fixture",
        },
        {
          sha256: "9a1d2e7c4b6f8a0c3e5d7f9b1a3c5e7d9f1b3d5f7a9c1e3b5d7f9a1c3e5b7d9f",
          media_state: "present",
          mime_type: "image/svg+xml",
          byte_size: 512,
          blob_url: MEDIA_REF_FIXTURE_IMAGE,
          thumb_url: MEDIA_REF_FIXTURE_IMAGE,
          width: 360,
          height: 220,
          source_path: "/Users/example/.codex/sessions/session-detail-stress.jsonl",
          source_offset: 209,
          json_pointer: "/message/content/1/image",
          original_kind: "ui_fixture",
        },
      ],
    }),
    makeEvent(210, "assistant", "2026-04-15T15:19:35Z", {
      tool_name: "exec_command",
      tool_input_json: {
        cmd: "make ui-capture PAGE=session-detail SCENE=session-detail-stress VIEWPORT=desktop NO_TRACE=1",
      },
      tool_call_id: "head-tool-4",
    }),
    makeEvent(211, "tool", "2026-04-15T15:20:05Z", {
      tool_name: "exec_command",
      tool_output_text: toolOutput(
        1,
        "30.0",
        "Error: page.waitForSelector: Timeout 5000ms exceeded.\nThe workspace did not mark data-screenshot-ready=true.",
      ),
      tool_call_id: "head-tool-4",
    }),
    // A successful action-tier command. Read-only searches classify as context
    // and stay one-liners, so the collapsed output preview only appears on a
    // command the salience rules call an action.
    makeEvent(212, "assistant", "2026-04-15T15:20:40Z", {
      tool_name: "exec_command",
      tool_input_json: {
        cmd: "make test-frontend",
        i: "Running the frontend suite",
      },
      tool_call_id: "head-tool-5",
    }),
    makeEvent(213, "tool", "2026-04-15T15:20:44Z", {
      tool_name: "exec_command",
      tool_call_id: "head-tool-5",
      tool_output_text: toolOutput(
        0,
        "4.1",
        [
          "bun run validate:types",
          "tsc --noEmit --skipLibCheck",
          "",
          "bun run test -- --run",
          "Test Files  12 passed (12)",
          "Tests  214 passed (214)",
          "Duration  3.42s",
        ].join("\n"),
      ),
    }),
    // Fresh ids (not 212/213 again): those were already spent above on the
    // "make test-frontend" call/result pair, and a repeated id silently drops
    // one of the two events from the built projection (Map-keyed by id) —
    // this pair used to vanish from the render entirely.
    makeEvent(2120, "assistant", "2026-04-15T15:21:00Z", {
      content_text:
        "The failure is useful: the session page readiness flag only flips after both workspace and projection finish. I need to mock the projection and turn endpoints too.",
    }),
    makeEvent(2130, "user", "2026-04-15T15:22:00Z", {
      content_text:
        "Exactly. Make this useful for catching the dumb stuff before I load production and notice padding, dull contrast, or labels that do not make sense.",
    }),
    makeEvent(214, "assistant", "2026-04-15T15:22:34Z", {
      content_text:
        "Agreed. This fixture should stress the parts you actually judge by eye: who said what, what is running now, how much work happened, and whether managed control is obvious.",
      turn_end: { duration_ms: 129_299, ended_at: "2026-04-15T15:22:35Z", message_count: 42 },
    }),
    makeEvent(2145, "system", "2026-04-15T15:22:36Z", {
      // Keep the provider-status row in the capture's tail viewport so the
      // visual check proves its compact rendering without scrolling.
      content_text: 'Background command "Run the checks" completed (exit code 0)',
      interaction_kind: "provider_notification",
    }),
    makeEvent(215, "assistant", "2026-04-15T15:22:37Z", {
      tool_name: "exec_command",
      tool_input_json: {
        cmd: "make ui-capture PAGE=session-detail SCENE=session-detail-stress VIEWPORT=mobile NO_TRACE=1",
      },
      tool_call_id: "head-tool-mobile-capture",
    }),
    makeEvent(2151, "tool", "2026-04-15T15:23:07Z", {
      tool_name: "exec_command",
      tool_output_text: toolOutput(0, "30.0", "Saved artifacts/ui-capture/session-detail.png"),
      tool_call_id: "head-tool-mobile-capture",
    }),
    // Spread across the last 30 minutes (not clustered at `now`) so the
    // Phase 4 activity sparkline (web/src/shared/instruments/
    // toolActivity.ts) has more than one non-empty minute bucket to draw —
    // otherwise every one of these polls lands in the same "now" bucket and
    // Sparkline correctly renders nothing.
    ...WAIT_POLL_TIMES.map(([hour, minute], index) => [
      makeEvent(220 + index * 2, "assistant", `2026-04-15T${hour}:${minute}:00Z`, {
        tool_name: "exec",
        tool_input_json: `const r=await tools.write_stdin({session_id:87859,chars:"",yield_time_ms:30000}); text(r);`,
        tool_call_id: `head-wait-${index}`,
        tool_presentation: codexWaitPresentation(87859),
      }),
      makeEvent(221 + index * 2, "tool", `2026-04-15T${hour}:${minute}:30Z`, {
        tool_name: "exec",
        tool_output_text: "Script still running",
        tool_call_id: `head-wait-${index}`,
      }),
    ]).flat(),
    // --- Dense recent tail (16:09:40 - 16:11:35, just before `now`):
    // reasoning rows whose collapsed first line carries markdown bold (item
    // 1), an activity group of plain reads (item 3's "Read 2 files"), a
    // named-run group ("Ran manual-app ×3 and 1 other"), an unnamed-run
    // group ("Ran 9 commands"), and a currently-running tool call with a
    // 60+ char label (items 3, 5, 8). ---
    makeEvent(2301, "system", "2026-04-15T16:09:40Z", {
      interaction_kind: "provider_reasoning",
      content_text:
        "Thinking:\n**Planning code deployment** and checking the manual-app workflow\nCross-checking the release steps against the manual-app runbook before pushing anything.",
    }),
    makeEvent(2302, "assistant", "2026-04-15T16:09:45Z", {
      tool_name: "Read",
      tool_input_json: { file_path: "domains/mytech/infrastructure/manual-apps/deploy.md" },
      tool_call_id: "tail-read-1",
    }),
    makeEvent(2303, "tool", "2026-04-15T16:09:45Z", {
      tool_name: "Read",
      tool_output_text: "## Manual app deployment\n1. Build image\n2. manual-app deploy\n3. Verify health",
      tool_call_id: "tail-read-1",
    }),
    makeEvent(2305, "assistant", "2026-04-15T16:09:52Z", {
      tool_name: "Read",
      tool_input_json: { file_path: "server/zerg/cli/deploy.py" },
      tool_call_id: "tail-read-2",
    }),
    makeEvent(2306, "tool", "2026-04-15T16:09:53Z", {
      tool_name: "Read",
      tool_output_text: "def deploy(): ...",
      tool_call_id: "tail-read-2",
    }),
    makeEvent(2307, "assistant", "2026-04-15T16:09:54Z", {
      tool_name: "Read",
      tool_input_json: { file_path: "server/zerg/cli/__init__.py" },
      tool_call_id: "tail-read-3",
    }),
    makeEvent(2308, "tool", "2026-04-15T16:09:55Z", {
      tool_name: "Read",
      tool_output_text: "from .deploy import deploy",
      tool_call_id: "tail-read-3",
    }),
    makeEvent(2309, "system", "2026-04-15T16:10:00Z", {
      interaction_kind: "provider_reasoning",
      content_text:
        "Thinking:\n**Deploying now** and watching manual-app for the rollout to finish\nRunning the deploy script against cinder and tailing its status output.",
    }),
    makeEvent(2310, "assistant", "2026-04-15T16:10:02Z", {
      tool_name: "exec_command",
      tool_input_json: { cmd: "manual-app deploy sauron-jobs" },
      tool_call_id: "tail-run-1",
      tool_presentation: namedRunPresentation("manual-app", "manual-app"),
    }),
    makeEvent(2311, "tool", "2026-04-15T16:10:03Z", {
      tool_name: "exec_command",
      tool_output_text: toolOutput(0, "1.0", "Deployed sauron-jobs"),
      tool_call_id: "tail-run-1",
    }),
    makeEvent(2312, "assistant", "2026-04-15T16:10:04Z", {
      tool_name: "exec_command",
      tool_input_json: { cmd: "manual-app deploy stopsign" },
      tool_call_id: "tail-run-2",
      tool_presentation: namedRunPresentation("manual-app", "manual-app"),
    }),
    makeEvent(2313, "tool", "2026-04-15T16:10:05Z", {
      tool_name: "exec_command",
      tool_output_text: toolOutput(0, "0.9", "Deployed stopsign"),
      tool_call_id: "tail-run-2",
    }),
    makeEvent(2314, "assistant", "2026-04-15T16:10:06Z", {
      tool_name: "exec_command",
      tool_input_json: { cmd: "manual-app deploy longhouse-web" },
      tool_call_id: "tail-run-3",
      tool_presentation: namedRunPresentation("manual-app", "manual-app"),
    }),
    makeEvent(2315, "tool", "2026-04-15T16:10:07Z", {
      tool_name: "exec_command",
      tool_output_text: toolOutput(0, "1.1", "Deployed longhouse-web"),
      tool_call_id: "tail-run-3",
    }),
    makeEvent(2316, "assistant", "2026-04-15T16:10:08Z", {
      tool_name: "exec_command",
      tool_input_json: { cmd: "docker compose restart worker" },
      tool_call_id: "tail-run-4",
    }),
    makeEvent(2317, "tool", "2026-04-15T16:10:09Z", {
      tool_name: "exec_command",
      tool_output_text: toolOutput(0, "0.6", "Restarted worker"),
      tool_call_id: "tail-run-4",
    }),
    makeEvent(2318, "system", "2026-04-15T16:10:20Z", {
      interaction_kind: "provider_reasoning",
      content_text:
        "Thinking:\n**Verifying deployment tasks** and tailing the health checks\nWaiting on the health-check script before declaring the rollout done.",
    }),
    ...Array.from({ length: 9 }, (_, index) => [
      makeEvent(2400 + index * 2, "assistant", `2026-04-15T16:10:${String(22 + index).padStart(2, "0")}Z`, {
        tool_name: "Bash",
        tool_input_json: { command: `curl -sf https://cinder.local/health/${index}` },
        tool_call_id: `tail-health-${index}`,
      }),
      makeEvent(2401 + index * 2, "tool", `2026-04-15T16:10:${String(22 + index).padStart(2, "0")}Z`, {
        tool_name: "Bash",
        tool_output_text: "ok",
        tool_call_id: `tail-health-${index}`,
      }),
    ]).flat(),
    makeEvent(2419, "system", "2026-04-15T16:11:00Z", {
      interaction_kind: "provider_reasoning",
      content_text:
        "Thinking:\n**Collecting the monitor result** and confirming Sauron sees the new commits\nRe-running the recapture at every viewport now that the density and trace-line changes are in.",
    }),
    makeEvent(2420, "assistant", "2026-04-15T16:11:35Z", {
      tool_name: "exec_command",
      tool_input_json: {
        cmd: "make ui-capture PAGE=session-detail SCENE=session-detail-stress VIEWPORT=2000x1200 NO_TRACE=1",
        i: "Recapturing every session-detail viewport now that the density and trace-line changes are in place",
      },
      tool_call_id: "tail-running-1",
      tool_call_state: "running",
    }),
  ];

  const items: AgentSessionProjectionItem[] = [
    ...rootEvents.map((event) => projectionEvent(event, ROOT_SESSION_ID)),
    {
      kind: "seam",
      session_id: SESSION_DETAIL_STRESS_SESSION_ID,
      timestamp: "2026-04-15T15:15:00Z",
      event: null,
      continued_from_session_id: ROOT_SESSION_ID,
      continuation_kind: "local",
      origin_label: "cinder",
      parent_origin_label: "earlier branch",
      parent_continuation_kind: null,
      branched_from_event_id: 104,
    },
    ...headEvents.map((event) => projectionEvent(event, SESSION_DETAIL_STRESS_SESSION_ID)),
  ];

  const projection: AgentSessionProjectionResponse = {
    root_session_id: ROOT_SESSION_ID,
    focus_session_id: SESSION_DETAIL_STRESS_SESSION_ID,
    head_session_id: SESSION_DETAIL_STRESS_SESSION_ID,
    path_session_ids: [ROOT_SESSION_ID, SESSION_DETAIL_STRESS_SESSION_ID],
    items,
    total: 1259,
    page_offset: 1239,
    branch_mode: "head",
    abandoned_events: 18,
  };

  const thread: AgentSessionThreadResponse = {
    root_session_id: ROOT_SESSION_ID,
    head_session_id: SESSION_DETAIL_STRESS_SESSION_ID,
    sessions: [rootSession, session],
  };

  const workspace: AgentSessionWorkspaceResponse = {
    session,
    thread,
    projection,
  };

  const turns: AgentSessionTurnsListResponse = {
    total: 2,
    turns: [
      {
        id: 77,
        session_id: SESSION_DETAIL_STRESS_SESSION_ID,
        request_id: "turn-session-detail-mobile-capture",
        state: "active",
        terminal_phase: null,
        error_code: null,
        user_event_id: 2130,
        durable_assistant_event_id: null,
        baseline_event_id: 214,
        baseline_observation_cursor: null,
        user_submitted_at: "2026-04-15T15:22:00Z",
        send_accepted_at: "2026-04-15T15:22:01Z",
        active_phase_observed_at: "2026-04-15T16:11:35Z",
        terminal_at: null,
        durable_at: null,
        created_at: "2026-04-15T15:22:00Z",
        updated_at: "2026-04-15T16:11:35Z",
      },
      {
        id: 76,
        session_id: SESSION_DETAIL_STRESS_SESSION_ID,
        request_id: "turn-session-detail-desktop-capture",
        state: "failed",
        terminal_phase: "failed",
        error_code: "capture_timeout",
        user_event_id: 201,
        durable_assistant_event_id: 212,
        baseline_event_id: 200,
        baseline_observation_cursor: null,
        user_submitted_at: "2026-04-15T15:16:00Z",
        send_accepted_at: "2026-04-15T15:16:01Z",
        active_phase_observed_at: "2026-04-15T15:16:40Z",
        terminal_at: "2026-04-15T15:21:00Z",
        durable_at: "2026-04-15T15:21:00Z",
        created_at: "2026-04-15T15:16:00Z",
        updated_at: "2026-04-15T15:21:00Z",
      },
    ],
  };

  return { session, thread, projection, workspace, turns };
}

/**
 * The same live session with an answered AskUserQuestion as its newest rows.
 * This is the shape behind "I answered in the terminal — does the card say
 * what I chose?": a Claude Helm session whose question was answered in the
 * original TUI, so the transcript carries the result but the runtime badge is
 * the stale hook state.
 */
export function buildSessionQuestionFixture(): SessionDetailFixture {
  const fixture = buildSessionDetailStressFixture();
  const sessionId = SESSION_DETAIL_STRESS_SESSION_ID;
  const toolCallId = "question-tool-1";

  const call: AgentEvent = makeEvent(2500, "assistant", "2026-04-15T16:11:40Z", {
    tool_name: "AskUserQuestion",
    tool_input_json: {
      questions: [
        {
          question:
            "Both canary instances are `failed` in the control plane while their containers serve 200, which blocks all demo deploys. How do you want it cleared?",
          header: "Canary fix",
          multiSelect: false,
          options: [
            {
              label: "Deploy T1 to the canary control plane",
              description:
                "The proper fix: the canary CP runs private 41bd5379f, which lacks the failed->active recovery I committed.",
            },
            {
              label: "Deprovision and recreate release-canary",
              description:
                "Faster, uses the supported /deprovision API on a throwaway tenant created today. Risk: if reprovisioning then fails, the canary is gone entirely.",
            },
            {
              label: "Leave it; I'll handle the canary",
              description: "I stop touching the canary ring entirely and report the exact state.",
            },
          ],
        },
      ],
    },
    tool_call_id: toolCallId,
  });
  const result: AgentEvent = makeEvent(2501, "tool", "2026-04-15T16:11:52Z", {
    tool_name: "AskUserQuestion",
    tool_output_text:
      'Your questions have been answered: "Both canary instances are `failed` in the control plane while their containers serve 200, which blocks all demo deploys. How do you want it cleared?"="Deploy T1 to the canary control plane". You can now continue with these answers in mind.',
    tool_call_id: toolCallId,
  });

  fixture.projection.items = [
    ...fixture.projection.items,
    projectionEvent(call, sessionId),
    projectionEvent(result, sessionId),
  ];
  return fixture;
}

/**
 * The same live session with a provider question open: the badge is the one
 * surface that has to say *what* is being asked of the user, and it must read
 * the server's copy rather than a client-fiction. Capture this frame to check
 * the header and composer wording for a question ("Needs your answer") as distinct
 * from a permission ("Needs approval").
 */
export function buildSessionAttentionFixture(): SessionDetailFixture {
  const fixture = buildSessionDetailStressFixture();
  const openedAt = "2026-04-15T16:11:00Z";
  fixture.session.session_state = makeSessionState({
    activity: {
      state: "quiescent",
      raw_kind: "idle",
      tool: null,
      source: "claude_hook",
      observed_at: openedAt,
      valid_until: null,
    },
    pending_interaction: {
      id: "interaction-1",
      kind: "question",
      opened_at: openedAt,
      resolved_at: null,
      provider_request_id: "toolu_01GwhuTaUTfCmuyuzQUiDAku",
      can_respond: false,
    },
    presentation: {
      primary: { key: "needs_answer", label: "Needs your answer", tone: "blocked", observed_at: openedAt },
      access: { key: "live_control", label: "Live control", tone: "live", observed_at: openedAt },
      transcript: null,
    },
  });
  return fixture;
}

/**
 * A live Helm session whose provider activity evidence expired while its
 * control lease stayed healthy: the shape behind "Last observed idle". Cursor
 * posts presence only on hook events, so every quiet session lands here ten
 * minutes after its last turn.
 */
export function buildSessionStaleObservationFixture(): SessionDetailFixture {
  const fixture = buildSessionDetailStressFixture();
  const observedAt = "2026-04-15T13:12:00Z";
  const leaseObservedAt = "2026-04-15T16:12:00Z";
  fixture.session.presence_state = null;
  fixture.session.active_tool = null;
  fixture.session.session_state = makeSessionState({
    run: { lifecycle: "running", started_at: "2026-04-15T12:00:00Z", ended_at: null },
    activity: {
      state: "unknown",
      raw_kind: "idle",
      tool: null,
      source: "cursor_hook",
      observed_at: observedAt,
      valid_until: "2026-04-15T13:25:00Z",
    },
    control: {
      ownership: "owned",
      connection: "connected",
      terminal_attached: true,
      observed_at: leaseObservedAt,
      actions: {
        send_input: { state: "available" },
        interrupt: { state: "available" },
        terminate: { state: "available" },
        reattach: { state: "unavailable", reason: "already_connected" },
        resume: { state: "unavailable", reason: "run_active" },
        start_turn: { state: "unavailable", reason: "not_console" },
        branch: { state: "unavailable", reason: "run_active" },
      },
    },
    host: { state: "online", observed_at: leaseObservedAt },
    presentation: {
      primary: {
        key: "no_recent_activity",
        label: "Last observed idle",
        tone: "quiet",
        observed_at: observedAt,
      },
      access: { key: "live_control", label: "Live control", tone: "live", observed_at: leaseObservedAt },
      transcript: null,
    },
  });
  return fixture;
}

export function buildSessionResumeFixture(): SessionDetailFixture {
  const fixture = buildSessionDetailStressFixture();
  const endedAt = "2026-04-15T16:12:00Z";
  fixture.session.ended_at = endedAt;
  fixture.session.status = "finished";
  fixture.session.presence_state = null;
  fixture.session.active_tool = null;
  fixture.session.runtime_display = null;
  fixture.session.runtime_facts = null;
  fixture.session.capabilities = {
    live_control_available: false,
    host_reattach_available: false,
    reply_to_live_session_available: false,
    display_label: "Ended on cinder",
    display_tone: "neutral",
    composer_enabled: false,
    composer_disabled_reason: "This session is closed.",
  };
  fixture.session.session_state = makeSessionState({
    disposition: { state: "closed", closed_at: endedAt, close_reason: "provider_exit" },
    run: { lifecycle: "ended", started_at: "2026-04-15T15:15:00Z", ended_at: endedAt },
    activity: { state: "quiescent", raw_kind: null, tool: null, observed_at: endedAt, valid_until: null },
    control: {
      ownership: "owned",
      connection: "disconnected",
      actions: {
        send_input: { state: "unavailable", reason: "run_ended" },
        interrupt: { state: "unavailable", reason: "run_ended" },
        terminate: { state: "unavailable", reason: "run_ended" },
        reattach: { state: "unavailable", reason: "run_ended" },
        resume: { state: "available" },
        branch: { state: "available" },
      },
    },
    host: { state: "online", observed_at: endedAt },
    presentation: {
      primary: { key: "ended", label: "Ended", tone: "neutral", observed_at: endedAt },
      access: { key: "resume_available", label: "Resume available", tone: "success", observed_at: endedAt },
      transcript: null,
    },
  });
  fixture.turns = { turns: [], total: 0 };
  return fixture;
}

// One frame per composer/route tone. The route class
// `session-workspace-route--tone-<tone>` and every energy-tinted surface
// (composer, gutter rule, runtime strip) key off
// `session_state.presentation.primary.tone`, so this is the fixture that lets
// an agent see all of them side by side without a live session.
//
// `unknown` is the one frame no served primary tone produces: it is the
// viewer's own verdict on an activity window that has passed, and its case
// below keeps the served `primary.tone` at `running` on purpose.
export const SESSION_TONES = ["running", "thinking", "active", "idle", "stalled", "blocked", "closed", "unknown"] as const;
export type SessionTone = (typeof SESSION_TONES)[number];

export function buildSessionToneFixture(tone: SessionTone): SessionDetailFixture {
  const fixture = buildSessionDetailStressFixture();
  const now = SESSION_DETAIL_STRESS_NOW;
  const access = { key: "live_control", label: "Live control", tone: "live", observed_at: now };
  const primary = (key: string, label: string) => ({ key, label, tone, observed_at: now });

  switch (tone) {
    case "running":
      return fixture;
    case "thinking":
      fixture.session.session_state = makeSessionState({
        activity: { state: "thinking", raw_kind: "thinking", tool: null, source: "managed_local_transport", observed_at: now, valid_until: "2026-04-15T16:26:35Z" },
        presentation: { primary: primary("thinking", "Thinking"), access, transcript: null },
      });
      return fixture;
    case "active":
      fixture.session.session_state = makeSessionState({
        activity: { state: "quiescent", raw_kind: "idle", tool: null, source: "managed_local_transport", observed_at: now, valid_until: null },
        delegation: {
          state: "pending",
          count: 2,
          kinds: { subagent: 1, shell: 1 },
          items: [
            {
              id: "agent-validate",
              kind: "subagent",
              status: "running",
              description: "Rebasing worktree and rerunning make validate",
              native_progress: {
                observed_at: now,
                status: "running",
                current_tool: "Bash",
                step_label: "Running a command",
              },
            },
            {
              id: "shell-watch",
              kind: "shell",
              status: "running",
              description: "make ship-watch",
            },
          ],
          recent_items: [],
          source: "claude_background_tasks",
          observed_at: now,
          valid_until: "2026-04-15T16:55:00Z",
        },
        presentation: { primary: primary("delegated_work", "Background · 1 agent · 1 command"), access, transcript: null },
      });
      return fixture;
    case "idle":
      fixture.session.session_state = makeSessionState({
        activity: { state: "quiescent", raw_kind: "idle", tool: null, source: "managed_local_transport", observed_at: now, valid_until: null },
        presentation: { primary: primary("idle", "Idle"), access, transcript: null },
      });
      return fixture;
    case "stalled":
      fixture.session.session_state = makeSessionState({
        activity: { state: "stalled", raw_kind: "running", tool: "exec_command", source: "managed_local_transport", observed_at: "2026-04-15T15:40:00Z", valid_until: "2026-04-15T15:55:00Z" },
        presentation: { primary: primary("stalled", "No progress for 31m"), access, transcript: null },
      });
      return fixture;
    case "blocked":
      fixture.session.session_state = makeSessionState({
        activity: { state: "quiescent", raw_kind: "waiting", tool: null, source: "managed_local_transport", observed_at: now, valid_until: null },
        presentation: { primary: primary("blocked", "Waiting for approval"), access, transcript: null },
      });
      return fixture;
    case "unknown":
      // The viewer's own verdict, not the server's: this snapshot was minted
      // while the turn was live, so `primary` still claims work and only the
      // reader's clock can tell that the window has passed. Neither working nor
      // broken, just unobserved -- the frame the "Activity uncertain" alarm used
      // to be painted on.
      fixture.session.session_state = makeSessionState({
        // The session-detail fixtures never carried a `working_set`, so
        // `openSession` was false and every tone frame fell to the closed-tier
        // quiet branch. This frame needs the open tier for its tone to exist.
        working_set: "open",
        activity: {
          state: "executing",
          raw_kind: "running",
          tool: "exec_command",
          source: "managed_local_transport",
          observed_at: "2026-04-15T15:50:00Z",
          valid_until: "2026-04-15T16:02:00Z",
        },
        presentation: {
          primary: { key: "executing", label: "Running a command", tone: "running", observed_at: "2026-04-15T15:50:00Z" },
          access,
          transcript: null,
        },
      });
      return fixture;
    case "closed": {
      const endedAt = "2026-04-15T16:12:00Z";
      fixture.session.ended_at = endedAt;
      fixture.session.status = "finished";
      fixture.session.presence_state = null;
      fixture.session.active_tool = null;
      fixture.session.runtime_display = null;
      fixture.session.runtime_facts = null;
      fixture.session.session_state = makeSessionState({
        disposition: { state: "closed", closed_at: endedAt, close_reason: "provider_exit" },
        run: { lifecycle: "ended", started_at: "2026-04-15T15:15:00Z", ended_at: endedAt },
        activity: { state: "quiescent", raw_kind: null, tool: null, observed_at: endedAt, valid_until: null },
        control: {
          ownership: "owned",
          connection: "disconnected",
          actions: {
            send_input: { state: "unavailable", reason: "run_ended" },
            interrupt: { state: "unavailable", reason: "run_ended" },
            terminate: { state: "unavailable", reason: "run_ended" },
            reattach: { state: "unavailable", reason: "run_ended" },
            resume: { state: "available" },
          },
        },
        host: { state: "online", observed_at: endedAt },
        presentation: {
          primary: { key: "ended", label: "Ended", tone, observed_at: endedAt },
          access: { key: "resume_available", label: "Resume available", tone: "success", observed_at: endedAt },
          transcript: null,
        },
      });
      fixture.turns = { turns: [], total: 0 };
      return fixture;
    }
  }
}

/**
 * Served `provider_notification` text, as the server ships it:
 * the envelope and the instruction to the model are gone, a header line leads,
 * and an output over 2000 characters keeps its header, an "…" line, and its
 * tail. `OMP_LONG` is the session 352dfbc4 notice that filled the viewport:
 * OMP's own 4,000-character cap shows at its end.
 */
export const PROVIDER_NOTICE_TEXT = {
  OMP_LONG: [
    "Background job bg_96 has completed.",
    "…",
    "ered job: zerg-tenant-data-reserve (cron=*/5 * * * *, enabled=True)",
    "2026-09-30 15:24:21,974 [INFO] sauron.jobs.registry: Registered job: llm-bench-opencode-dry-run (cron=0 9 * * *, enabled=False)",
    "2026-09-30 15:24:21,974 [INFO] sauron.jobs.registry: Registered job: llm-bench-discovery (cron=0 7 * * *, enabled=False)",
    "2026-09-30 15:24:21,974 [INFO] sauron.jobs.registry: Registered job: llm-bench-provider-discovery (cron=0 7 * * *, enabled=True)",
    "2026-09-30 15:24:21,975 [INFO] sauron.jobs.registry: Registered job: llm-bench-health (cron=0 8 * * *, enabled=False)",
    "2026-09-30 15:24:21,975 [INFO] sauron.jobs.registry: Registered job: llm-bench-invariant-watch (cron=0 */6 * * *, enabled=True)",
    "2026-09-30 15:24:21,975 [INFO] sauron.jobs.registry: Registered job: llm-bench-publication-check (cron=*/30 * * * *, enabled=True)",
    "2026-09-30 15:24:21,976 [INFO] sauron.jobs.registry: Registered job: llm-bench-umami-weekly (cron=0 15 * * 1, enabled=True)",
    "2026-09-30 15:24:21,976 [INFO] sauron.jobs.registry: Registered job: longhouse-hosted-storage-ops-alerts (cron=*/5 * * * *, enabled=True)",
    "2026-09-30 15:24:21,976 [INFO] sauron.jobs.registry: Registered job: longhouse-deploy-gate-health (cron=*/30 * * * *, enabled=True)",
    "2026-09-30 15:24:21,977 [INFO] sauron.jobs.registry: Registered job: traccar-watchdog (cron=0 */6 * * *, enabled=True)",
    "2026-09-30 15:24:22,038 [INFO] sauron.jobs.registry: Registered job: gmail-watchdog (cron=0 */2 * * *, enabled=True)",
    "2026-09-30 15:24:22,038 [INFO] sauron.jobs.registry: Registered job: life-hub-agent-archive-sync (cron=*/15 * * * *, enabled=True)",
    "2026-09-30 15:24:22,038 [INFO] sauron.jo",
    "[Output truncated. Showing first 4,000 characters.]",
    "Full output: artifact://335",
  ].join("\n"),
  OMP_CI: [
    "Background job bg_97 has completed.",
    "* main Deploy Factory · 36736390872",
    "Triggered via push about 1 minute ago",
    "",
    "JOBS",
    "✓ Deploy or roll back in 1m46s (ID 109959098753)",
    "  ✓ Set up job",
    "  ✓ Run actions/checkout@v4",
    "  ✓ Resolve desired state or rollback target",
    "  ✓ Require a green CI run for the promoted commit (deploy only)",
    "  ✓ Verify image exists on GHCR (deploy only)",
    "  ✓ Post Run actions/checkout@v4",
    "",
    "ANNOTATIONS",
    "! Node.js 20 is deprecated. The following actions target Node.js 20 but are being forced to run on Node.js 24: actions/checkout@v4.",
  ].join("\n"),
  OMP_SHORT: "Background job bg_1 has completed.\nSMOKE-STEP-1\nSMOKE-STEP-2\nSMOKE-STEP-3\nWall time: 180.02 seconds",
  CLAUDE_TASK: 'Background command "Run the checks" completed (exit code 0)',
} as const;

/**
 * A busy OMP session: background-job results between tool rows, the way
 * session 352dfbc4 looked once results were served as notification rows. The
 * long notices are what made each one fill the viewport; the header-only
 * Claude notice has nothing to open.
 */
export function buildSessionBackgroundNoticesFixture(): SessionDetailFixture {
  const fixture = buildSessionDetailStressFixture();
  const sessionId = SESSION_DETAIL_STRESS_SESSION_ID;
  const notice = (id: number, timestamp: string, text: string) =>
    makeEvent(id, "system", timestamp, { interaction_kind: "provider_notification", content_text: text });
  const events: AgentEvent[] = [
    makeEvent(3001, "user", "2026-04-15T16:00:00Z", {
      content_text: "Triage the Sauron alert emails and tell me which jobs are actually broken.",
    }),
    makeEvent(3002, "assistant", "2026-04-15T16:00:05Z", {
      tool_name: "Bash",
      tool_input_json: { command: "ssh clifford 'sauron jobs list'" },
      tool_call_id: "bn-list",
    }),
    makeEvent(3003, "tool", "2026-04-15T16:00:06Z", {
      tool_name: "Bash",
      tool_output_text: "Backgrounded early: the command keeps running as bg_96.",
      tool_call_id: "bn-list",
    }),
    notice(3004, "2026-04-15T16:01:10Z", PROVIDER_NOTICE_TEXT.OMP_LONG),
    makeEvent(3005, "system", "2026-04-15T16:01:20Z", {
      interaction_kind: "provider_reasoning",
      content_text: "Thinking:\nEvaluating factory rollout\nThe registry lists every job enabled; the alerts name three of them.",
    }),
    makeEvent(3006, "assistant", "2026-04-15T16:01:25Z", {
      tool_name: "Read",
      tool_input_json: { file_path: "sauron/jobs/registry.py" },
      tool_call_id: "bn-read-1",
    }),
    makeEvent(3007, "tool", "2026-04-15T16:01:26Z", {
      tool_name: "Read",
      tool_output_text: "def register(job): ...",
      tool_call_id: "bn-read-1",
    }),
    makeEvent(3008, "assistant", "2026-04-15T16:01:30Z", {
      tool_name: "Read",
      tool_input_json: { file_path: "sauron/jobs/alerts.py" },
      tool_call_id: "bn-read-2",
    }),
    makeEvent(3009, "tool", "2026-04-15T16:01:31Z", {
      tool_name: "Read",
      tool_output_text: "def alert(job): ...",
      tool_call_id: "bn-read-2",
    }),
    notice(3010, "2026-04-15T16:03:00Z", PROVIDER_NOTICE_TEXT.OMP_CI),
    makeEvent(3011, "assistant", "2026-04-15T16:03:10Z", {
      tool_name: "Bash",
      tool_input_json: { command: "gh run view 36736390872 --log-failed" },
      tool_call_id: "bn-gh",
    }),
    makeEvent(3012, "tool", "2026-04-15T16:03:12Z", {
      tool_name: "Bash",
      tool_output_text: "no failed steps",
      tool_call_id: "bn-gh",
    }),
    notice(3013, "2026-04-15T16:04:00Z", PROVIDER_NOTICE_TEXT.CLAUDE_TASK),
    notice(3014, "2026-04-15T16:04:10Z", PROVIDER_NOTICE_TEXT.OMP_SHORT),
    makeEvent(3015, "system", "2026-04-15T16:04:30Z", {
      interaction_kind: "compaction_boundary",
      content_text: "Conversation compacted",
      compaction: { key: "cb-3015", part: "marker", kind: "full", trigger: "auto", pre_tokens: 155_708, post_tokens: 9_412, duration_ms: 41_000 },
    } as Partial<AgentEvent>),
    makeEvent(3017, "system", "2026-04-15T16:04:31Z", {
      interaction_kind: "compaction_boundary",
      content_text:
        "This session is being continued from a previous conversation that ran out of context.\n\n" +
        "Summary:\n1. Primary request: find out why three alerting jobs stopped paging.\n2. Checked the registry and the factory deploy; both healthy.",
      compaction: { key: "cb-3015", part: "summary", kind: "full", summary: "text" },
    } as Partial<AgentEvent>),
    makeEvent(3016, "assistant", "2026-04-15T16:05:00Z", {
      content_text: "None of the three alerting jobs is broken: the registry is healthy and the factory deploy finished green.",
      turn_end: { duration_ms: 300_000, ended_at: "2026-04-15T16:05:01Z", message_count: 14 },
    }),
  ];
  fixture.projection.items = events.map((event) => projectionEvent(event, sessionId));
  return fixture;
}


/**
 * Two Antigravity stop notices at the same seam and a turn
 * footer carrying summed usage. Invented content.
 */
export function buildSessionDetailsRawFixture(): SessionDetailFixture {
  const fixture = buildSessionDetailStressFixture();
  const sessionId = SESSION_DETAIL_STRESS_SESSION_ID;
  const stopped = (id: number, timestamp: string, noticedAt: string, reason: string) =>
    makeEvent(id, "system", timestamp, {
      interaction_kind: "provider_notification",
      content_text:
        "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n" +
        `<SYSTEM_MESSAGE>\n[Message] timestamp=${noticedAt} sender=system priority=MESSAGE_PRIORITY_LOW content=[Notice] All your subagents and background tasks have been stopped due to ${reason}. If resuming work, please check on status and restart as needed.\n</SYSTEM_MESSAGE>`,
      task_notification: {
        task_id: "*",
        status: "cancelled",
        source: "antigravity_all_tasks_stopped",
        reason,
        noticed_at: noticedAt,
      },
    });
  const events: AgentEvent[] = [
    makeEvent(5001, "user", "2026-04-15T16:55:42Z", {
      content_text: "what does it look like when you push this to the limit? 'inter communications of llm layers'?",
    }),
    stopped(5002, "2026-04-15T17:00:43Z", "2026-04-15T16:44:10Z", "user force cancellation"),
    stopped(5003, "2026-04-15T17:00:43Z", "2026-04-15T16:55:42Z", "server restart"),
    makeEvent(5004, "assistant", "2026-04-15T17:01:05Z", {
      content_text:
        "Pushed to the limit, models with compatible KV layouts can exchange cached context directly: one model pays the prefill, another reads the same K/V tensors. That is the practical version today.\n\n" +
        "The frontier version is a shared residual stream between layers; it only works if both models agree on width and normalization, so the clean experiment is a frozen driving policy with a small adapter on the boundary.",
      turn_end: {
        duration_ms: 2600,
        ended_at: "2026-04-15T17:01:05Z",
        message_count: 4,
        outcome: "completed",
        usage: {
          input_tokens: 5510,
          output_tokens: 384,
          cache_read_input_tokens: 418550,
          cache_creation_input_tokens: 0,
          thinking_tokens: 120,
          context_tokens: 424060,
          context_window: 1_000_000,
          model: "gemini-4-neon",
          effort: "xhigh",
          calls: 2,
          cost_usd: 0.04,
        },
      },
    }),
  ];
  fixture.projection.items = events.map((event) => projectionEvent(event, sessionId));
  fixture.session.provider = "antigravity";
  fixture.session.status = "idle";
  fixture.session.presence_state = "idle";
  fixture.session.active_tool = null;
  fixture.session.display_phase = "Idle";
  return fixture;
}

/**
 * A Claude session after its last reply: two Monitors started by a subagent
 * report in (session 724880a0, 2026-12-04, showed 23 identical rows here),
 * then a background command ends. Each task is one row.
 */
export function buildSessionTaskStreamsFixture(): SessionDetailFixture {
  const fixture = buildSessionDetailStressFixture();
  const sessionId = SESSION_DETAIL_STRESS_SESSION_ID;
  const h100 = "[colab_lane] GPU H100 unavailable (rc=1); trying next candidate...";
  const a100 = "[colab_lane] GPU A100 unavailable (rc=1); trying next candidate...";
  const traceback = "Traceback (most recent call last)\n  File \"lane.py\", line 170, in allocate\nColabRequestError: Failed to issue request POST";
  const monitor = (id: number, timestamp: string, taskId: string, label: string, text: string) =>
    makeEvent(id, "system", timestamp, {
      interaction_kind: "provider_notification",
      content_text: `Monitor event: "${label}"`,
      task_notification: {
        task_id: taskId,
        summary: `Monitor event: "${label}"`,
        source: "queue_operation",
        stream_kind: "monitor",
        stream_label: label,
        event: text,
      },
    });
  const lane = "lane.py alpasim pilot progress";
  const laneTexts = [h100, h100, h100, traceback, a100, a100, h100, h100, h100, h100, a100, traceback, h100, h100, h100, h100, a100, h100, h100, h100, h100, h100, h100];
  const events: AgentEvent[] = [
    makeEvent(4001, "user", "2026-04-15T15:40:00Z", { content_text: "Pilot AlpaSim on a Colab GPU and tell me when a lane is up." }),
    makeEvent(4002, "assistant", "2026-04-15T15:47:28Z", {
      content_text: "The pilot is running in a background agent. I'll watch its Monitors and report when a lane allocates.",
    }),
    monitor(4003, "2026-04-15T15:48:20Z", "a100", "A100 AlpaSim pilot progress", "__RX_RC__"),
    ...laneTexts.map((text, index) =>
      monitor(4010 + index, `2026-04-15T15:${String(48 + Math.floor(index / 2)).padStart(2, "0")}:${index % 2 === 0 ? "27" : "51"}Z`, "bhpflwe8p", lane, text),
    ),
    monitor(4004, "2026-04-15T15:48:40Z", "a100", "A100 AlpaSim pilot progress", "__RX_RC__"),
    makeEvent(4040, "system", "2026-04-15T16:05:02Z", {
      interaction_kind: "provider_notification",
      content_text: 'Background command "Wait for lane allocation or failure" completed (exit code 0)',
      task_notification: {
        task_id: "bxnjwu5rd",
        status: "completed",
        summary: 'Background command "Wait for lane allocation or failure" completed (exit code 0)',
        source: "queue_operation",
        stream_kind: "shell",
        stream_label: "Wait for lane allocation or failure",
      },
    }),
  ];
  events.sort((a, b) => a.timestamp.localeCompare(b.timestamp));
  fixture.projection.items = events.map((event) => projectionEvent(event, sessionId));
  return fixture;
}

/** Parked Console state with the persistent Longhouse close receipt at tail. */
export function buildSessionParkedCloseFixture(): SessionDetailFixture {
  const fixture = buildSessionDetailStressFixture();
  const now = SESSION_DETAIL_STRESS_NOW;
  fixture.session.provider = "claude";
  fixture.session.status = "idle";
  fixture.session.presence_state = "idle";
  fixture.session.active_tool = null;
  fixture.session.display_phase = "Idle";
  fixture.session.runtime_display = {
    ...(fixture.session.runtime_display as JsonObject),
    state: "idle",
    tone: "idle",
    headline: "2 background tasks still running",
    detail: "2 background tasks still running",
    phase_label: "Idle",
    compact_tool_label: null,
    is_live: false,
    is_executing: false,
    is_idle: true,
    is_managed_local_truth: true,
    has_signal: true,
    activity_recency: "fresh",
    lifecycle: "open",
  };
  fixture.session.session_state = makeSessionState({
    mode: "console",
    run: {
      id: "parked-run-close-fixture",
      lifecycle: "ended",
      started_at: "2026-04-15T15:15:00Z",
      ended_at: now,
    },
    working_set: "open",
    activity: {
      state: "quiescent",
      raw_kind: "idle",
      tool: null,
      source: "claude_console",
      observed_at: now,
      valid_until: null,
    },
    delegation: {
      state: "pending",
      count: 2,
      kinds: { monitor: 1, shell: 1 },
      items: [
        { id: "watch-branch", kind: "monitor", status: "running", description: "watch the branch" },
        { id: "integration-tests", kind: "shell", status: "running", description: "run the integration tests" },
      ],
      recent_items: [],
      source: "claude_console",
      observed_at: now,
      valid_until: "2026-04-15T16:42:00Z",
    },
    control: {
      ownership: "owned",
      connection: "connected",
      actions: {
        start_turn: { state: "available" },
        send_input: { state: "unavailable", reason: "use_start_turn" },
        interrupt: { state: "available" },
        terminate: { state: "unavailable", reason: "unsupported" },
        reattach: { state: "unavailable", reason: "not_helm" },
        resume: { state: "unavailable", reason: "not_helm" },
        branch: { state: "unavailable", reason: "not_supported" },
      },
    },
    presentation: {
      primary: { key: "delegated_work", label: "Background · 2 tasks", tone: "idle", observed_at: now },
      access: { key: "live_control", label: "Live control", tone: "live", observed_at: now },
      transcript: null,
    },
  });
  fixture.session.capabilities = {
    ...(fixture.session.capabilities as JsonObject),
    control_label: "console",
    can_start_turn: true,
    can_interrupt_active_turn: false,
  };
  fixture.turns = { turns: [], total: 0 };
  return fixture;
}

/**
 * An Antigravity Helm session after its turn ended while a command it
 * started in the background keeps running (agy's Stop says fullyIdle false):
 * the turn reads as over ("1 command still running", no Stop, no steer), the
 * finished plan is one quiet line, and the plan call in the transcript opens
 * as its steps. Invented content.
 */
export function buildSessionAntigravityBackgroundFixture(): SessionDetailFixture {
  const fixture = buildSessionDetailStressFixture();
  const sessionId = SESSION_DETAIL_STRESS_SESSION_ID;
  const now = SESSION_DETAIL_STRESS_NOW;
  const steps = [
    { title: "Reindex the archive and check timers", status: "done" },
    { title: "Inspect the detector container image", status: "done" },
    { title: "Extend the camera health check", status: "done" },
    { title: "Clean the stale build directory", status: "done" },
  ];
  const events: AgentEvent[] = [
    makeEvent(4001, "user", "2026-04-15T16:00:00Z", { content_text: "Do the obvious maintenance and leave the long jobs running." }),
    makeEvent(4002, "assistant", "2026-04-15T16:00:04Z", {
      tool_name: "update_steps",
      tool_input_json: { steps: steps.map((step, index) => ({ ...step, status: index === 0 ? "in_progress" : "pending" })) },
      tool_call_id: "ag-plan-1",
      tool_intent: "0/4 · Reindex the archive and check timers",
    }),
    makeEvent(4003, "tool", "2026-04-15T16:00:04Z", { tool_name: "update_steps", tool_output_text: "", tool_call_id: "ag-plan-1" }),
    makeEvent(4004, "assistant", "2026-04-15T16:00:10Z", {
      tool_name: "run_command",
      tool_input_json: { CommandLine: "make reindex-archive" },
      tool_call_id: "ag-reindex",
      tool_intent: "Reindex the archive",
    }),
    makeEvent(4005, "tool", "2026-04-15T16:00:11Z", {
      tool_name: "run_command",
      tool_output_text: "Tool is running as a background task with task id: conv/task-12",
      tool_call_id: "ag-reindex",
      tool_call_state: "running",
    }),
    makeEvent(4006, "assistant", "2026-04-15T16:09:30Z", {
      tool_name: "update_steps",
      tool_input_json: { steps },
      tool_call_id: "ag-plan-2",
      tool_intent: "4/4 · Clean the stale build directory",
    }),
    makeEvent(4007, "tool", "2026-04-15T16:09:30Z", { tool_name: "update_steps", tool_output_text: "", tool_call_id: "ag-plan-2" }),
    makeEvent(4008, "assistant", "2026-04-15T16:10:00Z", {
      content_text: "All four are done. The reindex is still running in the background; I'll report when it finishes.",
      turn_end: {
        duration_ms: 600_000, ended_at: "2026-04-15T16:10:00Z", message_count: 8,
        pending_background: { count: 1, kinds: { shell: 1 }, summary: "1 command", details: ["Reindex the archive · No outcome recorded"] },
      },
    }),
  ];
  fixture.projection.items = events.map((event) => projectionEvent(event, sessionId));
  fixture.session.provider = "antigravity";
  fixture.session.status = "idle";
  fixture.session.presence_state = "idle";
  fixture.session.active_tool = null;
  fixture.session.display_phase = "Idle";
  fixture.session.checklist = {
    items: steps.map((step) => ({ title: step.title, status: "completed" })),
    counts: { total: 4, done: 4, in_progress: 0 },
    current_title: null,
    updated_at: "2026-04-15T16:09:30Z",
    provider_tool: "update_steps",
    state: "complete",
  };
  fixture.session.session_state = makeSessionState({
    mode: "helm",
    activity: {
      state: "quiescent",
      raw_kind: "idle",
      tool: null,
      source: "antigravity_hook",
      observed_at: now,
      valid_until: null,
    },
    delegation: {
      state: "pending",
      count: 1,
      kinds: { shell: 1 },
      items: [
        {
          id: "conv/task-12",
          kind: "shell",
          status: "running",
          description: "Reindex the archive",
          started_at: "2026-04-15T16:00:11Z",
        },
      ],
      recent_items: [],
      source: "transcript",
      observed_at: "2026-04-15T16:00:11Z",
      valid_until: "2026-04-15T16:42:00Z",
    },
    presentation: {
      primary: { key: "delegated_work", label: "1 background command", tone: "idle", observed_at: now },
      access: { key: "live_control", label: "Live control", tone: "live", observed_at: now },
      transcript: null,
    },
  });
  fixture.turns = { turns: [], total: 0 };
  return fixture;
}

/**
 * The shape most sessions actually have when someone opens them: a Claude
 * Helm session, idle, about thirty messages over five asks, whose newest
 * assistant turn is a long prose answer (headings, bold lead-ins, bullets,
 * inline code). The stress fixture is mostly tool rows; this one is what the
 * reading column has to hold. Invented content.
 */
export function buildSessionProseIdleFixture(): SessionDetailFixture {
  const sessionId = SESSION_DETAIL_STRESS_SESSION_ID;
  const lastTurnEndedAt = "2026-04-15T16:02:40Z";
  const delegation = {
    state: "none",
    count: 0,
    kinds: {},
    source: "claude_hook",
    observed_at: lastTurnEndedAt,
    valid_until: null,
    items: [],
    recent_items: [],
  };
  const session = makeSession({
    id: sessionId,
    provider: "claude",
    project: "formula-lab",
    cwd: "/Users/example/git/formula-lab",
    git_repo: "https://github.com/example/formula-lab.git",
    git_branch: "main",
    started_at: "2026-04-15T14:54:00Z",
    last_activity_at: lastTurnEndedAt,
    timeline_anchor_at: lastTurnEndedAt,
    status: "idle",
    thread_root_session_id: sessionId,
    thread_head_session_id: sessionId,
    thread_continuation_count: 0,
    user_messages: 5,
    assistant_messages: 24,
    tool_calls: 85,
    summary_title: "Benchmark for AI-designed formula languages",
    summary:
      "Built a small harness that trains tiny models on spreadsheet-formula tasks written in several candidate languages and compares held-out pass rates.",
    first_user_message: "I want a benchmark that tells us which formula language a small model learns fastest.",
    usage_latest: {
      model: "claude-opus-5-5",
      effort: "high",
      context_tokens: 267_310,
      output_tokens: 1_840,
      thinking_tokens: 420,
      at: lastTurnEndedAt,
      label: "opus 5.5 · high · 267k ctx",
    },
    control: {
      managed_transport: "claude_channel",
      device_id: "cinder",
      attach_command: `longhouse claude --attach ${sessionId}`,
    },
    capabilities: {
      live_control_available: true,
      host_reattach_available: true,
      reply_to_live_session_available: true,
      can_follow_up: true,
      attach_images: true,
      can_steer_active_turn: true,
      display_label: "Live on cinder",
      display_tone: "success",
    },
    session_state: makeSessionState({
      run: { lifecycle: "running", started_at: "2026-04-15T14:54:00Z", ended_at: null },
      activity: {
        state: "quiescent",
        raw_kind: "idle",
        tool: null,
        source: "claude_hook",
        observed_at: lastTurnEndedAt,
        valid_until: null,
      },
      delegation,
      presentation: {
        primary: { key: "idle", label: "Idle", tone: "idle", observed_at: lastTurnEndedAt },
        access: { key: "live_control", label: "Live control", tone: "live", observed_at: lastTurnEndedAt },
        transcript: null,
      },
    }),
  });

  let nextId = 5000;
  const events: AgentEvent[] = [];
  const at = (hhmmss: string) => `2026-04-15T${hhmmss}Z`;
  const say = (role: "user" | "assistant", time: string, text: string, overrides: Partial<AgentEvent> = {}) =>
    events.push(makeEvent(nextId++, role, at(time), { content_text: text, ...overrides }));
  const tool = (time: string, name: string, input: unknown, output: string) => {
    const callId = `prose-tool-${nextId}`;
    events.push(makeEvent(nextId++, "assistant", at(time), { tool_name: name, tool_input_json: input, tool_call_id: callId }));
    events.push(makeEvent(nextId++, "tool", at(time), { tool_name: name, tool_output_text: output, tool_call_id: callId }));
  };
  const endTurn = (startedAt: string, endedAt: string, messageCount: number) => ({
    turn_end: {
      duration_ms: Date.parse(at(endedAt)) - Date.parse(at(startedAt)),
      ended_at: at(endedAt),
      message_count: messageCount,
      outcome: "completed" as const,
    },
  });

  say("user", "14:54:00", "I want a benchmark that tells us which formula language a small model learns fastest. Thoughts on how to set it up?");
  say("assistant", "14:54:20", "Let me look at what's in the repo first.");
  tool("14:54:30", "Bash", { command: "ls ~/git/formula-lab" }, "README.md\npyproject.toml\nsrc/\ntests/");
  say("assistant", "14:54:35", "Mostly empty, so we're starting fresh. Reading the README for any constraints.");
  tool("14:54:40", "Read", { file_path: "/Users/example/git/formula-lab/README.md" }, "# formula-lab\nScratch space for formula language experiments.");
  say(
    "assistant",
    "14:56:10",
    "The cleanest setup is a fixed task generator, one renderer per candidate language, and the same tiny model trained on each. Then the only thing that varies is the language.\n\nI'd start with four languages: classic spreadsheet syntax, a Lisp-style prefix form, a pipeline form (`range | filter | sum`), and a verbose English-like form.",
    endTurn("14:54:00", "14:56:10", 4),
  );

  say("user", "15:14:00", "Oh maybe I got confused earlier. Is the model trained per language, or once on all of them?");
  say(
    "assistant",
    "15:14:50",
    "Per language. Training once on all of them would let a strong language carry a weak one, and the comparison would stop meaning anything.",
    endTurn("15:14:00", "15:14:50", 2),
  );

  say("user", "15:22:00", "I was thinking RL could help here too, rewarding programs that pass hidden tests. Worth it at this size?");
  say("assistant", "15:22:30", "Checking whether anything reward-shaped exists yet.");
  tool("15:22:40", "Grep", { pattern: "reward", path: "src" }, "No matches found");
  say(
    "assistant",
    "15:24:00",
    "Yes, as a second phase. Supervised training gets each model to valid syntax; a short RL phase rewarded by hidden tests then shows which language leaves more room to improve. I'll keep RL behind a flag so the supervised numbers stand on their own.",
    endTurn("15:22:00", "15:24:00", 4),
  );

  // A pasted second opinion, wrapped the way Claude Code wraps a paste: the
  // turn outline must preview it as "[pasted] …", not the raw markup.
  say(
    "user",
    "15:26:00",
    '"""\n<pasted_content id="268e">\nA second opinion on the design: keep the task generator, but measure cost per program in tokens of the rendered language.\n</pasted_content id="268e">\n"""',
  );
  say(
    "assistant",
    "15:28:30",
    "Two things worth taking: deduplicate tasks by behaviour rather than by text, so held-out tasks are genuinely unseen; and report cost per program alongside pass rate, since a language that passes slightly less often but is half as long may still win.",
    endTurn("15:26:00", "15:28:30", 2),
  );

  say("user", "15:39:00", "We can start with my laptop. Build the first version and run an overfit check so we know the wiring works.");
  const toolTimes = ["15:40", "15:42", "15:44", "15:47", "15:50", "15:53", "15:56", "15:58"];
  // Claude narrates between tool calls; these short messages are most of a
  // real session's message count.
  const narration = [
    "Starting with the task generator, since every other phase reads its output.",
    "Generator is in. Adding one renderer per language next, with a round-trip test for each.",
    "The Lisp renderer double-quoted string literals; fixed and re-running the round trip.",
    "Renderers pass. Wiring the character-level model and the training loop.",
    "Training runs. The GPU is fast for training but slow for sampling, so I'm moving sampling to a CPU copy.",
    "Adding the RL phase behind a flag, rewarded by hidden tests.",
    "Overfit check on 16 tasks: every language reaches 1.0 after training.",
    "Running the full test suite before I write this up.",
  ];
  toolTimes.forEach((minute, index) => {
    say("assistant", `${minute}:00`, narration[index]);
    tool(
      `${minute}:00`,
      index % 3 === 0 ? "Edit" : "Bash",
      index % 3 === 0
        ? { file_path: `/Users/example/git/formula-lab/src/formula_lab/phase_${index}.py` }
        : { command: index === 7 ? "uv run pytest -q" : `uv run formula-lab overfit --step ${index}` },
      index === 7 ? "42 passed in 38.4s" : "ok",
    );
  });
  say(
    "assistant",
    "16:02:40",
    [
      "## Where things stand",
      "",
      "The first version is in and the overfit check passes. Here is what exists, what the check proved, and what I'd run next.",
      "",
      "### What I built",
      "",
      "- **Task generator:** chains of list operations (`map`, `filter`, `sort`, `sum` and so on) over small ranges. Duplicates are removed by behaviour, so held-out tasks are genuinely unseen.",
      "- **Renderers:** one per language. Each turns the same abstract task into source text, and a round-trip test proves every renderer parses its own output.",
      "- **Training loop:** generate tasks, render them in the language, train a small character-level model from scratch, evaluate, run reinforcement learning rewarded by passing hidden tests, then evaluate again. Each phase is timed.",
      "- **Comparison loop:** ranks languages by pass rate and by how their cost per program changes as models get bigger. For now it tries every language in the starting set; a learned language designer comes later.",
      "- **Commands:** `scripts/smoke.sh` runs the overfit check. `uv run pytest` takes about 40 s and covers every phase, including a test that forces mixed rewards so the RL update itself runs.",
      "",
      "**Overfit result** (16 tasks, ~800K-parameter model): all four languages reach 1.0 pass@1 after training and stay at 1.0 after RL. RL did update on most steps. This only proves the wiring works, not which language is better. Details are in `results/2026-04-15-overfit.md`.",
      "",
      "### Speed",
      "",
      "- The laptop GPU trains about 20× faster than its CPU but generates text token by token 6–14× slower. So training runs on the GPU and sampling runs on a CPU copy of the weights.",
      "- Other builds kept the machine at a load average of 8–23 throughout. That slowed everything several times over and made one safety hook time out twice.",
      "",
      // Wider than the column on a laptop: the table must scroll in its own
      // box, never break its words one letter per line.
      "| Phase | Device | Wall time | Tokens per second | Notes |",
      "| --- | --- | --- | --- | --- |",
      "| Supervised training | GPU (Metal) | 4m 12s | 18,400 | Batch 64, sequence length 256, mixed precision off |",
      "| Sampling for evaluation | CPU copy | 1m 05s | 2,900 | Token-by-token generation is faster on the CPU at this size |",
      "| RL phase | GPU + CPU | 6m 40s | 9,100 | Rewards from hidden tests; one update per 32 sampled programs |",
      "",
      "### Next step",
      "",
      "The first real comparison: 2,000 training tasks and 200 held-out, three model sizes (about 100K, 800K and 5M parameters), and all four languages, ranked by held-out pass rate and cost per program. It's one command (`uv run formula-lab search --sizes xs s m`). I'd start it once the other builds have finished, so the timings are clean. Tell me when to go, or I can start it now regardless.",
    ].join("\n"),
    endTurn("15:39:00", "16:02:40", 22),
  );

  const items = events.map((event) => projectionEvent(event, sessionId));
  const projection: AgentSessionProjectionResponse = {
    root_session_id: sessionId,
    focus_session_id: sessionId,
    head_session_id: sessionId,
    path_session_ids: [sessionId],
    items,
    total: items.length,
    page_offset: 0,
    branch_mode: "head",
    abandoned_events: 0,
  };
  const thread: AgentSessionThreadResponse = { root_session_id: sessionId, head_session_id: sessionId, sessions: [session] };
  return {
    session,
    thread,
    projection,
    workspace: { session, thread, projection },
    turns: { turns: [], total: 0 },
  };
}

/** Inline and display math across the answer surfaces agents actually write. */
export function buildSessionMathFixture(): SessionDetailFixture {
  const fixture = buildSessionProseIdleFixture();
  const items = fixture.projection.items;
  for (let i = items.length - 1; i >= 0; i--) {
    const event = items[i].event;
    if (
      event?.role === "assistant" &&
      typeof event.content_text === "string" &&
      event.content_text.includes("## Where things stand")
    ) {
      event.content_text = [
        "## Where things stand",
        "",
        "Under the shared model \\(\\mathbb{E}[C_i(v)] = \\lambda_i v + \\alpha v^\\beta\\), the arms differ by \\(\\frac{\\mathbb{E}[C_i(v) - C_j(v)]}{v} = \\lambda_i - \\lambda_j\\).",
        "",
        "\\[",
        "\\mathbb{E}[C_i(v)] = \\sum_{t=1}^{T} \\frac{1}{T} \\sum_{a \\in \\mathcal{A}} \\frac{\\exp(Q_i(s_t, a) / \\tau)}{\\sum_{a'} \\exp(Q_i(s_t, a') / \\tau)}",
        "\\]",
        "",
        "The update is $\\theta \\leftarrow \\theta + \\eta \\nabla_\\theta \\mathcal{L}(\\theta) = \\operatorname*{arg\\,min}_{\\theta} \\mathcal{R}(\\theta)$ and the pairwise matrix is:",
        "",
        "\\begin{pmatrix}",
        "1 & 0 & \\cdots & 0 \\\\",
        "0 & 1 & \\cdots & 0 \\\\",
        "\\vdots & \\vdots & \\ddots & \\vdots \\\\",
        "0 & 0 & \\cdots & 1",
        "\\end{pmatrix}",
        "",
        "\\begin{aligned}",
        "a &= b + c \\\\",
        "d &= \\frac{e}{f}",
        "\\end{aligned}",
        "",
        "\\[ f(x) = \\begin{cases} x^2 & x \\ge 0 \\\\ -x & x < 0 \\end{cases} \\]",
        "",
        "Inline `\\(x\\)` inside a code span stays code, while $x \\in \\mathbb{R}^d$ and $\\hat{y} = \\sqrt[3]{x^2 + y^2}$ render.",
      ].join("\n");
      break;
    }
  }
  return fixture;
}

/**
 * The prose-idle session run as Console (headless, a fresh dispatch per turn),
 * which is the only mode whose composer offers a model for the next turn. No
 * other scene rendered that picker, so its menu opening off-screen went
 * unseen (2026-10-06).
 */
export function buildSessionConsoleFixture(): SessionDetailFixture {
  const fixture = buildSessionProseIdleFixture();
  const now = "2026-04-15T16:02:40Z";
  fixture.session.selected_model = "claude-opus-5-5";
  fixture.session.origin_kind = "console";
  fixture.session.control = {
    ...(fixture.session.control as JsonObject),
    managed_transport: "claude_console",
  };
  fixture.session.capabilities = {
    ...(fixture.session.capabilities as JsonObject),
    control_label: "console",
    can_start_turn: true,
    can_steer_active_turn: false,
    display_label: "Console on cinder",
  };
  fixture.session.session_state = makeSessionState({
    mode: "console",
    run: { id: "console-run-fixture", lifecycle: "ended", started_at: "2026-04-15T15:39:00Z", ended_at: now },
    working_set: "open",
    activity: {
      state: "quiescent",
      raw_kind: "idle",
      tool: null,
      source: "claude_console",
      observed_at: now,
      valid_until: null,
    },
    delegation: {
      state: "none",
      count: 0,
      kinds: {},
      source: "claude_console",
      observed_at: now,
      valid_until: null,
      items: [],
      recent_items: [],
    },
    control: {
      ownership: "owned",
      connection: "connected",
      actions: {
        start_turn: { state: "available" },
        send_input: { state: "unavailable", reason: "use_start_turn" },
        interrupt: { state: "unavailable", reason: "no_active_turn" },
        terminate: { state: "unavailable", reason: "unsupported" },
        reattach: { state: "unavailable", reason: "not_helm" },
        resume: { state: "unavailable", reason: "not_helm" },
        branch: { state: "unavailable", reason: "not_supported" },
      },
    },
    presentation: {
      primary: { key: "idle", label: "Idle", tone: "idle", observed_at: now },
      access: { key: "live_control", label: "Live control", tone: "live", observed_at: now },
      transcript: null,
    },
  });
  fixture.thread.sessions = [fixture.session];
  fixture.workspace = { ...fixture.workspace, session: fixture.session, thread: fixture.thread };
  return fixture;
}

/** A Console run the CLI refused because the model id was mistyped. */
export function buildSessionConsoleModelFailedFixture(): SessionDetailFixture {
  const fixture = buildSessionConsoleFixture();
  const now = "2026-04-15T16:02:40Z";
  fixture.session.selected_model = "claude-opus-5.5";
  const state = fixture.session.session_state as JsonObject;
  fixture.session.session_state = {
    ...state,
    run: { id: "console-run-fixture", lifecycle: "ended", started_at: "2026-04-15T16:02:31Z", ended_at: now, end_reason: "provider_model_unavailable" },
    presentation: {
      ...(state.presentation as JsonObject),
      primary: { key: "provider_model_unavailable", label: "Model unavailable", tone: "blocked", observed_at: now },
    },
  };
  fixture.thread.sessions = [fixture.session];
  fixture.workspace = { ...fixture.workspace, session: fixture.session, thread: fixture.thread };
  return fixture;
}

export function buildSessionHelmConsoleContinueFixture(): SessionDetailFixture {
  const fixture = buildSessionProseIdleFixture();
  const now = "2026-04-15T16:02:40Z";
  fixture.session.provider = "antigravity";
  fixture.session.device_id = "cinder";
  fixture.session.selected_model = "gemini-4-neon-high";
  fixture.session.model = "gemini-4-neon-high";
  fixture.session.origin_kind = null;
  fixture.session.ended_at = now;
  fixture.session.hud = {
    ...(fixture.session.hud as JsonObject),
    model: "gemini-4-neon-high",
    provider: "antigravity",
  };
  fixture.session.control = {
    ...(fixture.session.control as JsonObject),
    managed_transport: "antigravity_helm_channel",
  };
  fixture.session.capabilities = {
    ...(fixture.session.capabilities as JsonObject),
    control_label: "console",
    input_mode: "console",
    composer_enabled: true,
    composer_placeholder: "Message",
    target_machine_name: "cinder",
    target_machine_online: true,
    continuation_escalates_approval: true,
    composer_disabled_reason: null,
    send_disabled_reason: null,
    can_start_turn: true,
    can_send_input: true,
    can_resume: true,
    can_steer_active_turn: false,
    display_label: "Send",
    attach_images: true,
  };
  fixture.session.session_state = makeSessionState({
    mode: "helm",
    run: {
      id: "helm-run-ended-fixture",
      lifecycle: "ended",
      started_at: "2026-04-15T15:39:00Z",
      ended_at: now,
      end_reason: "user_closed",
    },
    working_set: "history",
    activity: {
      state: "quiescent",
      raw_kind: "idle",
      tool: null,
      source: "antigravity_helm",
      observed_at: now,
      valid_until: null,
    },
    control: {
      ownership: "owned",
      connection: "disconnected",
      actions: {
        start_turn: { state: "available" },
        send_input: { state: "unavailable", reason: "run_ended" },
        interrupt: { state: "unavailable", reason: "run_ended" },
        terminate: { state: "unavailable", reason: "run_ended" },
        reattach: { state: "unavailable", reason: "run_ended" },
        resume: { state: "available" },
        branch: { state: "available" },
      },
    },
    presentation: {
      primary: { key: "idle", label: "Idle", tone: "idle", observed_at: now },
      access: null,
      transcript: null,
    },
  });
  fixture.thread.sessions = [fixture.session];
  fixture.workspace = { ...fixture.workspace, session: fixture.session, thread: fixture.thread };
  return fixture;
}

export function buildSessionShadowConsoleContinueFixture(): SessionDetailFixture {
  const fixture = buildSessionHelmConsoleContinueFixture();
  const { session } = fixture;
  const state = session.session_state as JsonObject;
  session.control = { device_id: session.device_id };
  session.origin_kind = "shadow";
  session.provider = "claude";
  session.selected_model = session.model = "claude-opus-5-5";
  session.hud = { ...(session.hud as JsonObject), provider: session.provider, model: session.model };
  session.capabilities = {
    ...(session.capabilities as JsonObject),
    composer_placeholder: "Continue in Console",
    can_resume: false,
  };
  const blocked = { state: "unavailable", reason: "observe_only" };
  session.session_state = makeSessionState({
    ...state,
    mode: "shadow",
    run: null,
    delegation: { state: "none", count: 0, items: [] },
    activity: { ...(state.activity as JsonObject), source: null },
    control: {
      ownership: "unowned",
      connection: "not_applicable",
      actions: {
        start_turn: { state: "available" },
        send_input: blocked,
        interrupt: blocked,
        terminate: blocked,
        reattach: blocked,
        resume: blocked,
        branch: blocked,
      },
    },
  });
  return fixture;
}

/**
 * The console fixture mid-turn: a running call, background agents and Stop,
 * so the console toolbar (attach, live line, model, actions) has a frame with
 * everything in it at once.
 */
export function buildSessionConsoleRunningFixture(): SessionDetailFixture {
  const fixture = buildSessionConsoleFixture();
  const running = buildSessionRunningCallFixture(false);
  const available = { state: "available" };
  const notApplicable = { state: "unavailable", reason: "not_applicable" };
  fixture.session.capabilities = {
    ...(fixture.session.capabilities as JsonObject),
    can_steer_active_turn: true,
  };
  fixture.session.last_activity_at = running.session.last_activity_at;
  fixture.session.timeline_anchor_at = running.session.timeline_anchor_at;
  fixture.session.session_state = makeSessionState({
    mode: "console",
    control: {
      ownership: "owned",
      connection: "connected",
      actions: {
        start_turn: available,
        send_input: available,
        interrupt: available,
        terminate: { state: "unavailable", reason: "unsupported" },
        reattach: { state: "unavailable", reason: "not_helm" },
        resume: { state: "unavailable", reason: "not_helm" },
        branch: notApplicable,
      },
    },
  });
  fixture.projection = running.projection;
  fixture.thread.sessions = [fixture.session];
  fixture.workspace = {
    ...fixture.workspace,
    session: fixture.session,
    projection: fixture.projection,
    thread: fixture.thread,
  };
  return fixture;
}

/**
 * Sends the transcript never recorded (Bug C, 2026-10-07): the Console session
 * where a steer and two phone sends were delivered but Claude never wrote them
 * down, so web showed none of them. Each receipt below is what the server
 * serves; the transcript rows come from the prose-idle session.
 *  - 15:14 is linked to its transcript row: it must render once, as that row.
 *  - 15:22 has the same text as its transcript row but no link (the linker
 *    refused an ambiguous resend): it must render once, as that row.
 *  - 15:16 phone send and 15:44:30 steer were delivered and never recorded:
 *    they stand at their send time, between the rows around them.
 *  - 16:03 was handed over, then its run failed before Claude read it: it
 *    reads "Not delivered", not "Sent".
 * Invented content.
 */
/**
 * An OMP Console session on cube with a send Longhouse saved: OMP is starting
 * for it (`starting`), or cube is offline so it waits (`offline`).
 */
export function buildSessionSendReceiptsFixture(): SessionDetailFixture {
  const fixture = buildSessionConsoleFixture();
  fixture.session.provider = "omp";
  fixture.session.device_id = "cube";
  fixture.session.control = {
    ...(fixture.session.control as JsonObject),
    device_id: "cube",
    managed_transport: "omp_console",
  };
  fixture.session.capabilities = {
    ...(fixture.session.capabilities as JsonObject),
    target_machine_name: "cube",
  };
  fixture.thread.sessions = [fixture.session];
  fixture.workspace = { ...fixture.workspace, session: fixture.session, thread: fixture.thread };
  return fixture;
}

export function buildSessionSendGoalReplyFixture(): SessionDetailFixture {
  const fixture = buildSessionConsoleRunningFixture();
  const sessionId = fixture.session.id;
  const at = (time: string) => `2026-04-15T${time}Z`;
  fixture.session.provider = "codex";
  fixture.session.selected_model = "gpt-6.3-astra";
  fixture.session.summary_title = "Fix cube SSD and set up new drives";
  fixture.session.timeline_title = "Fix cube SSD and set up new drives";
  fixture.session.origin_kind = "console";
  const state = fixture.session.session_state as JsonObject;
  fixture.session.session_state = {
    ...state,
    mode: "console",
    run: { ...(state.run as JsonObject), lifecycle: "running", started_at: at("16:02:50"), ended_at: null },
    activity: {
      state: "executing",
      raw_kind: "running",
      tool: "shell",
      source: "codex_app_server",
      observed_at: at("16:02:40"),
      valid_until: at("16:20:00"),
    },
    turn: { started_at: at("16:02:50"), active_call_count: 1, lead_call: null },
    presentation: {
      ...(state.presentation as JsonObject),
      primary: { key: "executing", label: "Running a command", tone: "running", observed_at: at("16:02:40") },
    },
  };
  fixture.session.last_activity_at = at("16:02:40");
  fixture.session.timeline_anchor_at = at("16:02:40");
  const events: AgentEvent[] = [
    makeEvent(8901, "assistant", at("16:02:30"), { content_text: "Earlier work is complete." }),
    makeEvent(8902, "assistant", at("16:02:58"), {
      content_text:
        "I'll use the Estate, Cube, and backup procedures to check what's changed since the audit and tackle the largest remaining sources of waste.",
    }),
    makeEvent(8903, "assistant", at("16:03:02"), {
      tool_name: "Bash",
      tool_input_json: { command: "hostname; date -u" },
      tool_call_id: "goal-shell-1",
      tool_call_state: "completed",
    }),
    makeEvent(8904, "tool", at("16:03:03"), {
      tool_name: "Bash",
      tool_output_text: "cube-ws",
      tool_call_id: "goal-shell-1",
    }),
  ];
  const items = events.map((event) => projectionEvent(event, sessionId));
  fixture.projection = { ...fixture.projection, items, total: items.length };
  fixture.workspace = { ...fixture.workspace, session: fixture.session, projection: fixture.projection };
  fixture.thread = { ...fixture.thread, sessions: [fixture.session] };
  fixture.workspace.thread = fixture.thread;
  return fixture;
}

/**
 * OMP on a model that runs its tools inside one long reply: the stream dropped
 * and came back, two calls finished, one runs, and a steer waits for the reply
 * to end. Invented content.
 */
export function buildSessionHeldSteerFixture(): SessionDetailFixture {
  const fixture = buildSessionSendGoalReplyFixture();
  const sessionId = fixture.session.id;
  const at = (time: string) => `2026-04-15T${time}Z`;
  fixture.session.provider = "omp";
  fixture.session.selected_model = null;
  fixture.session.summary_title = "Compare three sort benchmarks";
  fixture.session.timeline_title = "Compare three sort benchmarks";
  const state = fixture.session.session_state as JsonObject;
  fixture.session.session_state = {
    ...state,
    activity: {
      ...(state.activity as JsonObject),
      tool: "bash",
      source: "omp_print",
      live_work: {
        open_calls: ["held-3"],
        retry: null,
        unread_inputs: 1,
        steer_point: "reply_end",
        can_deliver_now: true,
      },
    },
  };
  const call = (id: number, time: string, callId: string, command: string, running = false) =>
    makeEvent(id, "assistant", at(time), {
      tool_name: "bash",
      tool_input_json: { command },
      tool_call_id: callId,
      tool_call_state: running ? "running" : "completed",
    });
  const events: AgentEvent[] = [
    makeEvent(8951, "user", at("16:00:10"), { content_text: "Run the three sort benchmarks and compare them." }),
    makeEvent(8952, "assistant", at("16:00:20"), { content_text: "I'll build once, then run the three benchmarks one after another." }),
    call(8953, "16:00:30", "held-1", "make bench-build"),
    makeEvent(8954, "system", at("16:01:40"), {
      content_text: "Reconnected: stream closed",
      interaction_kind: "provider_notification",
      api_error: { stop_reason: "error", error: "stream closed", terminal: false, headline: "Reconnected" },
    }),
    call(8955, "16:01:45", "held-2", "./bench merge --size 1e7"),
    call(8956, "16:02:50", "held-3", "./bench radix --size 1e7", true),
  ];
  const items = [
    ...events.map((event) => projectionEvent(event, sessionId)),
    {
      kind: "input",
      session_id: sessionId,
      timestamp: at("16:03:00"),
      placement: "tail",
      input: SESSION_HELD_STEER_RECEIPTS[0],
    },
  ] as typeof fixture.projection.items;
  fixture.projection = { ...fixture.projection, items, total: items.length };
  fixture.workspace = { ...fixture.workspace, session: fixture.session, projection: fixture.projection };
  return fixture;
}

export const SESSION_HELD_STEER_RECEIPTS = [
  {
    id: 9401,
    live_input_id: "held-steer",
    client_request_id: "ios-held-steer",
    text: "Add the memory use of each one too.",
    origin: "user",
    intent: "steer",
    status: "delivered",
    delivery_status: "delivered",
    delivery: "waiting_for_agent",
    attachments: [],
    turn: null,
    created_at: "2026-04-15T16:03:00Z",
  },
];

export const SESSION_SEND_GOAL_REPLY_RECEIPTS = [
  {
    id: 9301,
    live_input_id: "send-goal",
    client_request_id: "web-send-goal",
    text:
      "/goal audit, test, and continue to remove, deduplicating, and reorganizing data from all disks and cloud object storage",
    intent: "auto",
    status: "delivered",
    delivery_status: "delivered",
    attachments: [],
    created_at: "2026-04-15T16:02:50Z",
    turn: {
      turn_id: "goal-turn",
      receipt_id: "send-goal",
      run_id: "goal-run",
      state: "active",
      origin: "user",
      is_fresh: true,
      started_at: "2026-04-15T16:02:50Z",
    },
  },
] as const;

const SEND_RECEIPT_BASE = {
  id: 9201,
  live_input_id: "send-receipt",
  client_request_id: "web-send-receipt",
  text: "Fix the login test and run the suite again.",
  intent: "auto",
  status: "delivering",
  delivery_status: "delivering",
  attachments: [],
  created_at: "2026-04-15T16:02:50Z",
} as const;

export const SESSION_SEND_STARTING_RECEIPTS = [
  {
    ...SEND_RECEIPT_BASE,
    turn: { turn_id: "send-turn", receipt_id: "send-receipt", run_id: "send-run", state: "active", origin: "user", is_fresh: true },
  },
] as const;

export const SESSION_SEND_OFFLINE_RECEIPTS = [
  {
    ...SEND_RECEIPT_BASE,
    waiting_for_machine: true,
    turn: { turn_id: "send-turn", receipt_id: "send-receipt", run_id: "send-run", state: "starting", origin: "user", is_fresh: true },
  },
] as const;

export const SESSION_UNRECORDED_INPUT_RECEIPTS = [
  {
    id: 9101,
    live_input_id: "linked-input",
    client_request_id: "web-linked-input",
    durable_event_id: "fixture-linked-event",
    text: "Oh maybe I got confused earlier. Is the model trained per language, or once on all of them?",
    intent: "auto",
    status: "delivered",
    delivery_status: "delivered",
    attachments: [],
    turn: { turn_id: "linked-turn", receipt_id: "linked-input", run_id: "linked-run", state: "completed", origin: "user", is_fresh: true },
    created_at: "2026-04-15T15:13:59Z",
  },
  {
    id: 9102,
    live_input_id: "phone-unrecorded",
    client_request_id: "ios-phone-unrecorded",
    text: "Use the same random seed for every language so the runs are comparable.",
    intent: "auto",
    status: "delivered",
    delivery_status: "delivered",
    attachments: [],
    turn: { turn_id: "phone-turn", receipt_id: "phone-unrecorded", run_id: "phone-run", state: "completed", origin: "user", is_fresh: true },
    created_at: "2026-04-15T15:16:00Z",
  },
  {
    id: 9103,
    live_input_id: "unlinked-echo",
    client_request_id: "ios-unlinked-echo",
    text: "I was thinking RL could help here too, rewarding programs that pass hidden tests. Worth it at this size?",
    intent: "auto",
    status: "delivered",
    delivery_status: "delivered",
    attachments: [],
    turn: { turn_id: "echo-turn", receipt_id: "unlinked-echo", run_id: "echo-run", state: "completed", origin: "user", is_fresh: true },
    created_at: "2026-04-15T15:21:59Z",
  },
  {
    id: 9104,
    live_input_id: "steer-unrecorded",
    client_request_id: "ios-steer-unrecorded",
    text: "TLDR: what is each phase generating, and how?",
    intent: "steer",
    status: "delivered",
    delivery_status: "delivered",
    attachments: [],
    turn: null,
    created_at: "2026-04-15T15:44:30Z",
  },
  {
    id: 9105,
    live_input_id: "lost-input",
    client_request_id: "ios-lost-input",
    text: "Start the full comparison now.",
    intent: "auto",
    status: "delivered",
    delivery_status: "delivered",
    attachments: [],
    turn: { turn_id: "lost-turn", receipt_id: "lost-input", run_id: "lost-run", state: "failed", origin: "user", is_fresh: true },
    created_at: "2026-04-15T16:03:10Z",
  },
] as const;

export function buildSessionUnrecordedInputsFixture(): SessionDetailFixture {
  const fixture = buildSessionConsoleFixture();
  const linked = fixture.projection.items.find(
    (item) => item.kind === "event" && item.event.role === "user" && item.event.timestamp === "2026-04-15T15:14:00Z",
  );
  if (linked?.kind === "event") {
    linked.event.input_origin = { authored_via: "longhouse", origin: "user", client_request_id: "web-linked-input" };
  }
  // The server serves each unlinked receipt as an input row where it placed
  // it (inputs=rows): a send after the newest row it had, a steer after the
  // step it arrived during. The linked one is its transcript row.
  const items = [...fixture.projection.items];
  const timeOf = (item: (typeof items)[number]) => (item.kind === "event" ? item.event.timestamp ?? "" : "");
  for (const receipt of SESSION_UNRECORDED_INPUT_RECEIPTS) {
    if ("durable_event_id" in receipt && receipt.durable_event_id) continue;
    const at = receipt.created_at;
    let after = -1;
    if (receipt.intent === "steer") {
      after = items.findIndex((item) => item.kind === "event" && timeOf(item) > at);
      if (after < 0) after = items.length - 1;
    } else {
      items.forEach((item, index) => {
        if (item.kind === "event" && timeOf(item) <= at) after = index;
      });
    }
    items.splice(after + 1, 0, {
      kind: "input",
      session_id: fixture.session.id,
      timestamp: at,
      placement: "anchored",
      input: { ...receipt, origin: "user" },
    } as (typeof items)[number]);
  }
  fixture.projection.items = items;
  return fixture;
}

/**
 * The session rail's list: the timeline's first page, with the open session
 * plus neighbours spanning live work, an active question, auth required, an
 * unread Console result, failure, idle, ended and uncertain states.
 */
export function buildRailSessionsFixture(active: AgentSession): JsonObject {
  const now = SESSION_DETAIL_STRESS_NOW;
  const idleState = (endedAt: string) =>
    makeSessionState({
      working_set: "recent",
      activity: { state: "quiescent", raw_kind: null, tool: null, observed_at: endedAt, valid_until: null },
      delegation: { state: "none", count: 0, kinds: {}, source: "claude_hook", observed_at: endedAt, valid_until: null, items: [], recent_items: [] },
      last_result_at: endedAt,
      presentation: {
        primary: { key: "idle", label: "Idle", tone: "idle", observed_at: endedAt },
        access: { key: "live_control", label: "Live control", tone: "live", observed_at: endedAt },
        transcript: null,
      },
    });
  const neighbours: Array<Partial<AgentSession>> = [
    {
      id: "rail-reconnect",
      provider: "codex",
      summary_title: "Fix the flaky reconnect test",
      device_id: "cinder",
    },
    {
      id: "rail-image-eval",
      provider: "codex",
      summary_title: "Image model eval plan",
      device_id: "cinder",
      session_state: makeSessionState({
        activity: { state: "quiescent", raw_kind: null, tool: null, observed_at: now, valid_until: null },
        delegation: { state: "none", count: 0, kinds: {}, source: "codex", observed_at: now, valid_until: null, items: [], recent_items: [] },
        pending_interaction: {
          id: "rail-question",
          kind: "question",
          opened_at: now,
          resolved_at: null,
          provider_request_id: "rail-question",
          can_respond: true,
        },
        presentation: {
          primary: { key: "needs_answer", label: "Needs your answer", tone: "blocked", observed_at: now },
          access: { key: "live_control", label: "Live control", tone: "live", observed_at: now },
          transcript: null,
        },
      }),
    },
    {
      id: "rail-backlog",
      provider: "claude",
      summary_title: "Drain the review backlog",
      device_id: "cinder",
      session_state: idleState("2026-04-15T15:40:00Z"),
    },
    {
      id: "rail-omp-hang",
      provider: "omp",
      summary_title: "OMP hang on a stuck pid",
      device_id: "cube",
    },
    {
      id: "rail-glm",
      provider: "omp",
      summary_title: "Add GLM 5.3 to the Bedrock router",
      device_id: "cinder",
      session_state: idleState("2026-04-15T11:02:00Z"),
    },
    {
      id: "rail-bracket",
      provider: "claude",
      summary_title: "Bracket v3 for the mouse camera",
      device_id: "cinder",
      ended_at: "2026-04-14T21:30:00Z",
      session_state: makeSessionState({
        working_set: "history",
        disposition: { state: "closed", closed_at: "2026-04-14T21:30:00Z", close_reason: "user_closed" },
        run: { lifecycle: "ended", started_at: "2026-04-14T20:00:00Z", ended_at: "2026-04-14T21:30:00Z" },
        activity: { state: "quiescent", raw_kind: null, tool: null, observed_at: "2026-04-14T21:30:00Z", valid_until: null },
        delegation: { state: "none", count: 0, kinds: {}, source: "claude_hook", observed_at: "2026-04-14T21:30:00Z", valid_until: null, items: [], recent_items: [] },
        last_result_at: "2026-04-14T21:30:00Z",
        presentation: {
          primary: { key: "ended", label: "Ended", tone: "closed", observed_at: "2026-04-14T21:30:00Z" },
          access: null,
          transcript: null,
        },
      }),
    },
    {
      id: "rail-gitops",
      provider: "codex",
      summary_title: "Deploy the gitops sync job",
      device_id: "cinder",
      session_state: makeSessionState({
        activity: { state: "unknown", raw_kind: null, tool: null, observed_at: "2026-04-15T15:58:00Z", valid_until: null },
        delegation: { state: "none", count: 0, kinds: {}, source: "codex", observed_at: now, valid_until: null, items: [], recent_items: [] },
        presentation: {
          primary: { key: "activity_unknown", label: "Activity unknown", tone: "quiet", observed_at: now },
          access: null,
          transcript: null,
        },
      }),
    },
    {
      id: "rail-failed",
      provider: "codex",
      summary_title: "Earlier run failed",
      device_id: "cinder",
      session_state: makeSessionState({
        working_set: "history",
        run: {
          lifecycle: "ended",
          started_at: "2026-04-15T15:30:00Z",
          ended_at: now,
          end_reason: "run_failed",
        },
        activity: { state: "unknown", raw_kind: null, tool: null, observed_at: now, valid_until: null },
        delegation: { state: "none", count: 0, kinds: {}, source: "codex", observed_at: now, valid_until: null, items: [], recent_items: [] },
        pending_interaction: {
          id: "rail-stale-question",
          kind: "question",
          opened_at: now,
          resolved_at: null,
          provider_request_id: "rail-stale-question",
          can_respond: false,
        },
        last_result_at: now,
        presentation: {
          primary: { key: "ended", label: "Run failed", tone: "blocked", observed_at: now },
          access: null,
          transcript: null,
        },
      }),
    },
    {
      id: "rail-auth-required",
      provider: "claude",
      summary_title: "Provider sign-in required",
      device_id: "cinder",
      session_state: makeSessionState({
        working_set: "history",
        run: {
          lifecycle: "ended",
          started_at: "2026-04-15T15:30:00Z",
          ended_at: now,
          end_reason: "provider_auth_required",
        },
        activity: { state: "quiescent", raw_kind: null, tool: null, observed_at: now, valid_until: null },
        delegation: { state: "none", count: 0, kinds: {}, source: "claude_hook", observed_at: now, valid_until: null, items: [], recent_items: [] },
        last_result_at: now,
        presentation: {
          primary: { key: "provider_auth_required", label: "Sign-in needed", tone: "blocked", observed_at: now },
          access: null,
          transcript: null,
        },
      }),
    },
    {
      id: "rail-unread-result",
      provider: "omp",
      summary_title: "Console result awaiting review",
      device_id: "cinder",
      session_state: makeSessionState({
        mode: "console",
        working_set: "history",
        run: {
          lifecycle: "ended",
          started_at: "2026-04-15T15:30:00Z",
          ended_at: "2026-04-15T15:40:00Z",
          end_reason: "run_completed",
        },
        activity: { state: "quiescent", raw_kind: null, tool: null, observed_at: "2026-04-15T15:40:00Z", valid_until: null },
        delegation: { state: "none", count: 0, kinds: {}, source: "console", observed_at: "2026-04-15T15:40:00Z", valid_until: null, items: [], recent_items: [] },
        unread: true,
        last_result_at: "2026-04-15T15:40:00Z",
        last_result_outcome: "completed",
        presentation: {
          primary: { key: "idle", label: "Idle", tone: "idle", observed_at: "2026-04-15T15:40:00Z" },
          access: null,
          transcript: null,
        },
      }),
    },
    {
      // Started days before the others, but the owner sent it input most
      // recently, so it leads Recent.
      id: "rail-rl-task",
      provider: "claude",
      summary_title: "RL task for AI-designed languages",
      device_id: "cinder",
      started_at: "2026-04-12T09:00:00Z",
      session_state: { ...idleState("2026-04-15T15:50:00Z"), last_user_input_at: "2026-04-15T15:55:00Z" },
    },
  ];
  // Rows the rail must leave on the Timeline (automation runs), and a prompt
  // headline wrapped in paste markup that the rail must name, not print.
  neighbours.push(
    {
      id: "rail-canary",
      provider: "codex",
      summary_title: "Canary SSE p95 latency regression",
      timeline_title: "Canary SSE p95 latency regression",
      device_id: "clifford-sauron",
      launch_actor: "automation",
      origin_kind: "test_or_canary",
    },
    {
      id: "rail-echo",
      provider: "omp",
      summary_title: "Run echo hello in bash",
      timeline_title: "Run echo hello in bash",
      device_id: "cinder",
      launch_surface: "test",
    },
    {
      id: "rail-pasted",
      provider: "claude",
      summary_title: null,
      timeline_title: '""" <pasted_content id="268e"> David - Staff Research on Scale\'s General Agents team',
      title_source: "prompt",
      first_user_message: '"""\n<pasted_content id="268e">\nDavid - Staff Research on Scale\'s General Agents team\n</pasted_content id="268e">',
      device_id: "cinder",
      session_state: idleState("2026-04-15T14:42:00Z"),
    },
  );
  const sessions = [active, ...neighbours.map((overrides) => makeSession(overrides))];
  return {
    sessions: sessions.map((head) => ({
      thread_id: head.id,
      timeline_anchor_at: head.timeline_anchor_at ?? now,
      head,
      continuation_count: 0,
      started_origin_label: null,
      head_origin_label: null,
    })),
    total: sessions.length,
    has_real_sessions: true,
  };
}

/**
 * A long research turn the way OMP records one: few messages, many thoughts,
 * each followed by the shell calls it caused (with OMP's `i` intent), one
 * edit, one failed call and one still running. The frame the narrated-steps
 * layout was built against (2026-10-07).
 */
/**
 * A Claude turn with commentary (commentary leads and its tools trail): text the
 * normalizer marked commentary, because its message stopped to call tools,
 * leads the tool rows after it; the answer stands at full weight.
 */
export function buildSessionClaudeNarrationFixture(): SessionDetailFixture {
  const fixture = buildSessionProseIdleFixture();
  const sessionId = fixture.session.id;
  const now = "2026-11-15T14:20:30Z";
  fixture.session.provider = "claude";
  fixture.session.project = "longhouse";
  fixture.session.summary_title = "Why the census fails on OMP";
  fixture.session.timeline_title = "Why the census fails on OMP";
  fixture.session.started_at = "2026-11-15T14:18:00Z";
  fixture.session.last_activity_at = now;
  fixture.session.timeline_anchor_at = now;
  fixture.session.user_messages = 1;
  fixture.session.assistant_messages = 3;
  fixture.session.tool_calls = 6;

  let nextId = 9100;
  const events: AgentEvent[] = [];
  const at = (hhmmss: string) => `2026-11-15T${hhmmss}Z`;
  const commentary = { phase: "commentary", phase_source: "derived" } as const;
  const say = (time: string, text: string, item: Record<string, string>) =>
    events.push(makeEvent(nextId++, "assistant", at(time), { content_text: text, item } as Partial<AgentEvent>));
  const call = (start: string, end: string, tool: string, input: Record<string, unknown>, output: string) => {
    const callId = `narration-tool-${nextId}`;
    events.push(makeEvent(nextId++, "assistant", at(start), { tool_name: tool, tool_input_json: input, tool_call_id: callId, tool_call_state: "completed" }));
    events.push(makeEvent(nextId++, "tool", at(end), { tool_name: tool, tool_output_text: output, tool_call_id: callId }));
  };

  events.push(makeEvent(nextId++, "user", at("14:18:00"), { content_text: "The census fails on OMP with 244k unknown lines. Find out why." }));
  say("14:18:05", "I'll check what the census reads under the OMP sessions directory and how the engine picks session files.", commentary);
  call("14:18:06", "14:18:07", "Bash", { command: "ls ~/.omp/agent/sessions | head", description: "List OMP session directories" }, "--Users-example-git-longhouse--\nobservation-pack");
  call("14:18:07", "14:18:08", "Read", { file_path: "scripts/qa/transcript_census.py" }, "1: #!/usr/bin/env python3");
  call("14:18:08", "14:18:09", "Grep", { pattern: "fn is_omp_session_file", path: "engine/src" }, "engine/src/discovery.rs:412");
  say("14:19:10", "The unknown lines come from observation-pack/ledger.jsonl, which is not a session. I'll make the census keep only files whose first record is the session header, as the engine does.", commentary);
  call("14:19:11", "14:19:12", "Edit", { file_path: "scripts/qa/transcript_census.py", old_string: "def files(", new_string: "def session_files(" }, "Edited scripts/qa/transcript_census.py");
  call("14:19:30", "14:20:20", "Bash", { command: "uv run python scripts/qa/transcript_census.py check --provider omp ~/.omp/agent/sessions", description: "Rerun the OMP census" }, "omp: 32 shapes, all classified");
  say("14:20:30", "The census now passes for OMP: the 244k lines were observation-pack ledgers, which the census no longer reads.", { phase: "final", phase_source: "derived" });

  const items = events.map((event) => projectionEvent(event, sessionId));
  fixture.projection = { ...fixture.projection, items, total: items.length };
  fixture.workspace = { ...fixture.workspace, session: fixture.session, projection: fixture.projection };
  fixture.thread = { ...fixture.thread, sessions: [fixture.session] };
  fixture.workspace.thread = fixture.thread;
  return fixture;
}

export function buildSessionResearchTurnFixture(): SessionDetailFixture {
  const fixture = buildSessionProseIdleFixture();
  const sessionId = fixture.session.id;
  const now = "2026-04-15T16:11:20Z";
  fixture.session.provider = "omp";
  fixture.session.project = "zeta";
  fixture.session.cwd = "/Users/example/git/zeta";
  fixture.session.summary_title = "Context fabric repo link request";
  fixture.session.timeline_title = "Context fabric repo link request";
  fixture.session.summary = "Find the repos behind Context Fabric and draft a reply.";
  fixture.session.started_at = "2026-04-15T15:58:00Z";
  fixture.session.last_activity_at = now;
  fixture.session.timeline_anchor_at = now;
  fixture.session.user_messages = 1;
  fixture.session.assistant_messages = 2;
  fixture.session.tool_calls = 103;
  fixture.session.usage_latest = {
    model: "deepseek-v4.1-flash",
    effort: null,
    context_tokens: 95_000,
    output_tokens: 1_200,
    thinking_tokens: 3_400,
    at: now,
    label: "deepseek v4.1 flash · 95k ctx",
  };
  fixture.session.session_state = makeSessionState({
    working_set: "open",
    activity: { state: "executing", raw_kind: "running", tool: "bash", source: "managed_local_transport", observed_at: now, valid_until: "2026-04-15T16:30:00Z" },
    presentation: {
      primary: { key: "executing", label: "Running a command", tone: "running", observed_at: now },
      access: { key: "live_control", label: "Live control", tone: "live", observed_at: now },
      transcript: null,
    },
  });

  let nextId = 7000;
  const events: AgentEvent[] = [];
  const at = (hhmmss: string) => `2026-04-15T${hhmmss}Z`;
  const think = (time: string, text: string) =>
    events.push(makeEvent(nextId++, "system", at(time), { interaction_kind: "provider_reasoning", content_text: `Thinking:\n${text}` }));
  const bash = (start: string, end: string | null, command: string, intent: string | null, output: string) => {
    const callId = `research-tool-${nextId}`;
    const input: Record<string, unknown> = { command };
    if (intent) input.i = intent;
    events.push(makeEvent(nextId++, "assistant", at(start), {
      tool_name: "Bash",
      tool_input_json: input,
      tool_call_id: callId,
      tool_call_state: end ? "completed" : "running",
    }));
    if (end) events.push(makeEvent(nextId++, "tool", at(end), { tool_name: "Bash", tool_output_text: output, tool_call_id: callId }));
  };

  events.push(makeEvent(nextId++, "user", at("15:58:00"), {
    content_text: "Jim's asking in Teams which repos make up Context Fabric. Find the current ones and draft me a reply.",
  }));
  think("16:09:40", [
    "So there's a Confluence page, \"MCP servers URLs code and tools\", that lists the deployed MCP endpoints and links each one to its repo.",
    "",
    "Before I tell Jim that knowledge-graph-mcp is the canonical entry point I should check it's actually on that list, and whether the registry in the monorepo agrees with the page.",
  ].join("\n"));
  bash("16:09:44", "16:09:45", "grep -rn \"knowledge-graph\" registry/", "Checking the MCP registry for knowledge-graph entries", "registry/mcp.yml:12: assistants-mcp-server\nregistry/mcp.yml:31: atlas-mcp");
  bash("16:09:45", "16:09:46", "glab api projects/2840", "Reading the context-service project record", "{\"id\":2840,\"default_branch\":\"main\"}");
  think("16:10:02", "Interesting: the MCP registry entries do NOT include knowledge-graph-mcp or context-service-mcp. Either the registry is stale or these are wired up some other way, per agent rather than through the gateway. I need to look at how the specialists declare their servers.");
  bash("16:10:04", "16:10:04", "ls specialists/context-center", null, "cc-planning-agent\nwhat-athena-knows-agent");
  bash("16:10:04", "16:10:05", "grep -l context-service specialists/*/agent.yml", "Finding agents that declare context-service", "specialists/what-athena-knows-agent/agent.yml");
  bash("16:10:05", "16:10:06", "echo == cc-planning-agent ==", null, "== cc-planning-agent ==");
  think("16:10:12", "cc-planning-agent is stale-ish: it still uses the knowledge_graph_prototype path and motel6 defaults, so it's the wrong thing to point Jim at. The readmes for context-center and assistants-mcp should say which one is current.");
  bash(
    "16:10:13",
    "16:10:21",
    "for p in 34870 2698; do glab api \"projects/$p\" | python3 -c 'import json,sys;d=json.load(sys.stdin);print(d[\"path_with_namespace\"])'; done",
    "Reading context-center and assistants-mcp readmes",
    "=== 34870 ===\nzeta-core/core-ai/athena-platform/specialists/context-center/what-athena-knows-agent | 2026-08-28\n**Naming:** agent.yml name: knowledge-graph is the SDK/deploy config id.\n\n=== 2698 ===\nzeta-aiml/gen-ai/ai-assistants/mcp-servers/assistants-mcp-server | 2026-10-06\n\nWall time: 7.74 seconds",
  );
  think("16:10:30", "Big find: what-athena-knows-agent reads \"Knowledge context from context-service-mcp (get_unified_context)\". That's the live consumer, so context-service is the real entry point and the answer for Jim starts there.");
  events.push(makeEvent(nextId++, "assistant", at("16:10:34"), {
    tool_name: "Edit",
    tool_input_json: {
      file_path: "/Users/example/git/zeta/drafts/jim-context-fabric-reply.md",
      old_string: "",
      new_string: "Hi Jim,\n\nContext Fabric today is six repos under the knowledge-graph subgroup.\nThe live entry point is context-service (GET /api/v2/context/unified).\n",
    },
    tool_call_id: "research-edit-1",
  }));
  events.push(makeEvent(nextId++, "tool", at("16:10:34"), { tool_name: "Edit", tool_output_text: "Created drafts/jim-context-fabric-reply.md", tool_call_id: "research-edit-1" }));
  bash("16:10:36", "16:10:38", "glab api \"projects/2840/search?scope=blobs&search=get_unified_context\"", "Finding where get_unified_context is defined", "context_service/api/v2/context.py\ncontext_service/services/unified_context_service.py");
  bash("16:10:38", "16:10:40", "glab api projects/2840/repository/files/context_service/services/unified_context_service.py/raw?ref=main", "Reading the unified context service", toolOutput(1, "1.9", "{\"message\":\"404 File Not Found\"}"));
  think("16:11:02", [
    "Default branch is main, yet the raw file 404s. The repository/files/:file_path/raw route needs the path URL-encoded (%2F); README.md worked earlier only because it has no slash.",
    "",
    "For nested paths I need to encode. Let me encode the path and read the service and the v2 route together.",
  ].join("\n"));
  bash("16:11:05", null, "enc(){ python3 -c \"import urllib.parse,sys;print(urllib.parse.quote(sys.argv[1],safe=''))\" \"$1\"; }; for f in context_service/services/unified_context_service.py context_service/api/v2/context.py; do glab api \"projects/2840/repository/files/$(enc $f)/raw?ref=main\" | head -60; done", "Locating unified context implementation", "");

  const items = events.map((event) => projectionEvent(event, sessionId));
  fixture.projection = { ...fixture.projection, items, total: items.length };
  fixture.workspace = { ...fixture.workspace, session: fixture.session, projection: fixture.projection };
  fixture.thread = { ...fixture.thread, sessions: [fixture.session] };
  fixture.workspace.thread = fixture.thread;
  return fixture;
}

/**
 * An Antigravity turn whose `view_file` result is a screenshot. The engine
 * reads the file the transcript's `media` entry names and ships it as a media
 * object, so the result row carries a media ref like any other provider's
 * tool-result image. The second result's file was deleted before shipping and
 * says so in its text.
 */
export function buildSessionAgyImageResultFixture(): SessionDetailFixture {
  const fixture = buildSessionProseIdleFixture();
  const sessionId = fixture.session.id;
  const now = "2026-11-10T18:08:40Z";
  fixture.session.provider = "antigravity";
  fixture.session.project = "formula-lab";
  fixture.session.cwd = "/Users/example/git/formula-lab";
  fixture.session.summary_title = "Why are these services degraded?";
  fixture.session.timeline_title = "Why are these services degraded?";
  fixture.session.summary = "Read the status screenshot and explain the red tiles.";
  fixture.session.started_at = "2026-11-10T18:06:50Z";
  fixture.session.last_activity_at = now;
  fixture.session.timeline_anchor_at = now;

  const sha = "4b1f0c7a9e2d4a3b8c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3";
  const events: AgentEvent[] = [];
  const at = (hhmmss: string) => `2026-11-10T${hhmmss}Z`;
  events.push(makeEvent(9000, "user", at("18:06:50"), { content_text: "why are these degraded? the screenshot is in the artifacts folder" }));
  events.push(makeEvent(9001, "assistant", at("18:07:10"), {
    tool_name: "view_file",
    tool_input_json: { AbsolutePath: "/Users/example/.gemini/antigravity-cli/brain/57781a55/.system_generated/logs/media/step_132_media_0.jpg" },
    tool_call_id: "antigravity-131-0",
    tool_call_state: "completed",
  }));
  events.push(makeEvent(9002, "tool", at("18:07:18"), {
    tool_name: "view_file",
    tool_output_text: "Showing binary file of type image/jpeg",
    tool_call_id: "antigravity-131-0",
    media_refs: [
      {
        sha256: sha,
        media_state: "present",
        mime_type: "image/jpeg",
        byte_size: 48213,
        width: 960,
        height: 540,
        blob_url: `/api/media/${sha}/blob`,
        thumb_url: `/api/media/${sha}/thumb`,
        original_kind: "inline_data_url",
      },
    ],
  }));
  events.push(makeEvent(9003, "assistant", at("18:07:30"), {
    tool_name: "view_file",
    tool_input_json: { AbsolutePath: "/Users/example/.gemini/antigravity-cli/brain/57781a55/.system_generated/logs/media/step_140_media_0.jpg" },
    tool_call_id: "antigravity-139-0",
    tool_call_state: "completed",
  }));
  events.push(makeEvent(9004, "tool", at("18:07:36"), {
    tool_name: "view_file",
    tool_output_text: "Showing binary file of type image/jpeg\n[image unavailable: step_140_media_0.jpg]",
    tool_call_id: "antigravity-139-0",
  }));
  events.push(makeEvent(9005, "assistant", at("18:08:40"), {
    content_text: "Two tiles are red: the queue worker has no heartbeat for 14 minutes and the sync job is crash-looping. The second screenshot was no longer on disk when Longhouse shipped it, so I only read the first.\n\n![Status board](https://media.example.com/status-board.png)",
  }));

  const items = events.map((event) => projectionEvent(event, sessionId));
  fixture.projection = { ...fixture.projection, items, total: items.length };
  fixture.workspace = { ...fixture.workspace, session: fixture.session, projection: fixture.projection };
  fixture.thread = { ...fixture.thread, sessions: [fixture.session] };
  fixture.workspace.thread = fixture.thread;
  return fixture;
}

/**
 * A 41-minute Bash call still running in a Claude session, with a declared
 * 60-minute timeout. `expired` lets the work claim lapse three minutes before
 * the capture clock, the frame where the row must go still and say it cannot
 * confirm the call (RunningCallRow.tsx).
 */
export function buildSessionRunningCallFixture(expired: boolean): SessionDetailFixture {
  const fixture = buildSessionProseIdleFixture();
  const sessionId = fixture.session.id;
  const observedAt = expired ? "2026-04-15T16:09:00Z" : "2026-04-15T16:11:56Z";
  const validUntil = expired ? "2026-04-15T16:10:00Z" : "2026-04-15T16:20:00Z";
  fixture.session.summary_title = "RL task for AI-designed languages";
  fixture.session.timeline_title = "RL task for AI-designed languages";
  fixture.session.last_activity_at = observedAt;
  fixture.session.timeline_anchor_at = observedAt;
  fixture.session.tool_calls = 427;
  fixture.session.session_state = makeSessionState({
    working_set: "open",
    activity: { state: "executing", raw_kind: "running", tool: "Bash", source: "claude_hook", observed_at: observedAt, valid_until: validUntil },
    presentation: {
      primary: { key: "executing", label: "Running a command", tone: "running", observed_at: observedAt },
      access: { key: "live_control", label: "Live control", tone: "live", observed_at: observedAt },
      transcript: null,
    },
  });

  let nextId = 8000;
  const events: AgentEvent[] = [];
  const at = (hhmmss: string) => `2026-04-15T${hhmmss}Z`;
  events.push(makeEvent(nextId++, "user", at("15:24:00"), {
    content_text: "Run the Stage A basis search on the NAND family, then record round 4 in the essence doc.",
  }));
  events.push(makeEvent(nextId++, "system", at("15:28:40"), {
    interaction_kind: "provider_reasoning",
    content_text: "Thinking:\nv12 of the search script is ready. Six processes keeps the laptop usable; the top 20 bases are enough to compare against round 3. It will take a while, so I'll record round 4 in the essence doc while it runs.",
  }));
  events.push(makeEvent(nextId++, "assistant", at("15:29:10"), {
    tool_name: "Edit",
    tool_input_json: {
      file_path: "/Users/example/git/formula-lab/scripts/basis_search_l0.py",
      old_string: "",
      new_string: Array.from({ length: 12 }, (_, index) => `# stage A step ${index}`).join("\n"),
    },
    tool_call_id: "running-edit-1",
  }));
  events.push(makeEvent(nextId++, "tool", at("15:29:22"), { tool_name: "Edit", tool_output_text: "Updated basis_search_l0.py", tool_call_id: "running-edit-1" }));
  events.push(makeEvent(nextId++, "assistant", at("15:30:07"), {
    tool_name: "Bash",
    tool_input_json: {
      command: "uptime && time uv run python scripts/basis_search_l0.py --generator nand --seed 0 --procs 6 --top 20 2>&1 | grep -v -i warn",
      description: "Run Stage A basis search on NAND-generated family",
      timeout: 3_600_000,
    },
    tool_call_id: "running-bash-1",
    tool_call_state: "running",
  }));

  const items = events.map((event) => projectionEvent(event, sessionId));
  fixture.projection = { ...fixture.projection, items, total: items.length };
  fixture.workspace = { ...fixture.workspace, session: fixture.session, projection: fixture.projection };
  fixture.thread = { ...fixture.thread, sessions: [fixture.session] };
  fixture.workspace.thread = fixture.thread;
  return fixture;
}

/**
 * An agent that writes no thoughts and starts seven calls at once (Codex,
 * Antigravity): the work box holds calls alone, says how many run out of view,
 * and shows what the newest one prints from the live stream.
 */
export function buildSessionCallBurstFixture(): SessionDetailFixture {
  const fixture = buildSessionRunningCallFixture(false);
  const sessionId = fixture.session.id;
  const at = "2026-04-15T16:11:50Z";
  const commands = [
    "cd /Users/example/git/formula-lab && git status --short",
    "rg -n 'basis_cost' scripts/",
    "ssh lab-1 'nvidia-smi'",
    "ls runs/round4",
    "sed -n 1,120p scripts/basis_search_l0.py",
    "uv run ruff check scripts/ --output-format concise --config /Users/example/git/formula-lab/pyproject.toml",
    "uv run pytest -q tests/",
  ];
  const calls = commands.map((command, index) =>
    makeEvent(8200 + index, "assistant", at, {
      tool_name: "exec_command", tool_input_json: { cmd: command }, tool_call_id: `burst-${index}`, tool_call_state: "running",
    }),
  );
  const items = [fixture.projection.items[0]!, ...calls.map((event) => projectionEvent(event, sessionId))];
  fixture.session.provider = "codex";
  fixture.session.transcript_preview = {
    kind: "tool", event_id: 9, role: "assistant", text: commands[6]!, tool_name: "exec_command", tool_call_id: "burst-6", tool_call_state: "running",
    tool_output_text: "collected 212 items\ntests/test_basis.py ........................ [ 11%]\ntests/test_grammar.py .................... [ 21%]\n",
    event_origin: "live_provisional", timestamp: at, is_provisional: true, is_complete: false, is_stale: false,
  } as SessionDetailFixture["session"]["transcript_preview"];
  fixture.projection = { ...fixture.projection, items, total: items.length };
  fixture.workspace = { ...fixture.workspace, session: fixture.session, projection: fixture.projection };
  return fixture;
}

/**
 * The same Claude session after its Bash call returned, while Claude compacts
 * its context mid-turn (PreCompact seen, PostCompact not yet): the live state
 * says "Compacting context", not a silent "Thinking", and the finished
 * call's preview is not offered as what is happening now.
 */
export function buildSessionCompactingFixture(): SessionDetailFixture {
  const fixture = buildSessionRunningCallFixture(false);
  const sessionId = fixture.session.id;
  const observedAt = "2026-04-15T16:11:20Z";
  const validUntil = "2026-04-15T16:21:20Z";
  fixture.session.session_state = makeSessionState({
    working_set: "open",
    activity: { state: "thinking", raw_kind: "compacting", source: "claude_hook", observed_at: observedAt, valid_until: validUntil },
    // The Bash call returned before Claude started compacting: no call runs.
    turn: { started_at: "2026-04-15T15:24:00Z", active_call_count: 0, lead_call: null },
    presentation: {
      primary: {
        key: "compacting",
        label: "Compacting context",
        tone: "thinking",
        observed_at: observedAt,
      },
      access: { key: "live_control", label: "Live control", tone: "live", observed_at: observedAt },
      transcript: null,
    },
  });
  const items = fixture.projection.items.map((item) =>
    item.event?.tool_call_id === "running-bash-1" ? { ...item, event: { ...item.event, tool_call_state: "completed" } } : item,
  );
  items.push(
    projectionEvent(
      makeEvent(8100, "tool", "2026-04-15T16:11:02Z", {
        tool_name: "Bash",
        tool_output_text: "top 20 bases written to runs/round4/nand.json\nreal 41m02s",
        tool_call_id: "running-bash-1",
      }),
      sessionId,
    ),
  );
  fixture.projection = { ...fixture.projection, items, total: items.length };
  fixture.workspace = { ...fixture.workspace, session: fixture.session, projection: fixture.projection };
  fixture.thread = { ...fixture.thread, sessions: [fixture.session] };
  fixture.workspace.thread = fixture.thread;
  return fixture;
}

/**
 * OMP in goal mode on a Cursor model, mid-turn: the turn's message is not
 * written yet, so its tools are the provisional starts OMP records as each
 * begins (`item.kind = tool_start`); the plan arrives live and the goal sits
 * with the title in the header.
 */
export function buildSessionOmpGoalFixture(): SessionDetailFixture {
  const fixture = buildSessionRunningCallFixture(false);
  const sessionId = fixture.session.id;
  const at = (hhmmss: string) => `2026-04-15T${hhmmss}Z`;
  fixture.session.provider = "omp";
  fixture.session.summary_title = "Redo and harden the report site";
  fixture.session.timeline_title = "Redo and harden the report site";
  fixture.session.goal = {
    objective:
      "Rebuild and ship v2 of the report site end to end so it runs on its own with full coverage. Done means all unit and API tests pass, the dashboard is checked in a real browser, and every change is committed.",
    status: "active",
    at: at("16:11:00"),
    tokens_used: 97_761,
    time_used_seconds: 948,
  };
  fixture.session.checklist = {
    items: [
      { title: "Calibrate the reduce prompt on the dev set", status: "completed", group: "Tasks" },
      { title: "Score once on the sealed holdout set", status: "completed", group: "Tasks" },
      { title: "Build the v2 codebase with one SQLite database", status: "in_progress", group: "Tasks" },
      { title: "Build the v2 dashboard", status: "pending", group: "Tasks" },
      { title: "Run the test suite and check the page in a browser", status: "pending", group: "Tasks" },
    ],
    counts: { total: 5, done: 2, in_progress: 1 },
    current_title: "Build the v2 codebase with one SQLite database",
    updated_at: at("16:10:51"),
    provider_tool: "todo",
    state: "active",
  };
  let nextId = 9000;
  const start = (hhmmss: string, tool: string, callId: string, input: Record<string, unknown>, state: "running" | "completed") =>
    makeEvent(nextId++, "assistant", at(hhmmss), {
      tool_name: tool,
      tool_input_json: input,
      tool_call_id: callId,
      tool_call_state: state,
      item: { kind: "tool_start" },
    });
  const events: AgentEvent[] = [
    makeEvent(nextId++, "user", at("15:49:18"), {
      content_text: "Rebuild and ship v2 of the report site end to end. Done means all tests pass and the page is checked in a real browser.",
    }),
    start("15:49:29", "read", "0_tool_b805", { path: "/Users/example/git/report-site/questions.md" }, "completed"),
    start("15:49:29", "read", "1_tool_b805", { path: "/Users/example/git/report-site/hub/systems.json" }, "completed"),
    start("15:50:52", "bash", "0_tool_6668", { command: "uv run python validation/label.py score dev-v1" }, "completed"),
    start("15:52:34", "bash", "0_tool_ccea", { command: "uv run scan.py run mr-dev-v4 --set dev-v1 --reduce-model sonnet" }, "completed"),
    start("15:53:53", "read", "0_tool_ef9a", { path: "/Users/example/git/report-site/hub/app.py" }, "completed"),
    start("16:11:40", "edit", "0_tool_5ed4", { path: "/Users/example/git/report-site/core/verify.py" }, "running"),
    start("16:11:41", "bash", "1_tool_5ed4", { command: "uv run pytest -q hub/tests" }, "running"),
  ];
  const items = events.map((event) => projectionEvent(event, sessionId));
  fixture.projection = { ...fixture.projection, items, total: items.length };
  fixture.workspace = { ...fixture.workspace, session: fixture.session, projection: fixture.projection };
  fixture.thread = { ...fixture.thread, sessions: [fixture.session] };
  fixture.workspace.thread = fixture.thread;
  return fixture;
}

/**
 * Full Claude Code 2.1.325 fidelity scene showcasing:
 * - 1.0M context HUD (`13% of 1.0M`), $cost, cumulative duration, git branch, worktree, permission mode
 * - Active parent turn alongside an expandable live roster (running + waiting agents, shells, monitors)
 * - Nested spawn_depth=2 subagent tree, structured task notifications, waiting marker, API retry notice,
 *   withheld reasoning, commentary phase, microcompact boundary, and away recap banner
 */
export function buildSessionClaudeFidelityFixture(): SessionDetailFixture {
  const fixture = buildSessionProseIdleFixture();
  const sessionId = fixture.session.id;
  const now = SESSION_DETAIL_STRESS_NOW;

  Object.assign(fixture.session as JsonObject, {
    provider: "claude",
    project: "zerg",
    cwd: "/Users/example/git/zerg/control-plane",
    git_branch: "main",
    home_label: "cinder",
    device_id: "cinder",
    provider_title: "Close remaining Claude fidelity gaps",
    summary_title: "Close remaining Claude fidelity gaps",
    timeline_title: "Close remaining Claude fidelity gaps",
    permission_mode: "bypassPermissions",
    worktree: { name: "claude-fidelity", branch: "claude-fidelity", path: "/Users/example/git/_wt/claude-fidelity" },
    recap: {
      text: "Completed backend runtime and ingest fidelity; 2 subagents and 4 monitors remain active.",
      at: "2026-04-15T16:11:00Z",
    },
    pending_background_agent_count: 3,
    session_crons: [
      { id: "cron-ring", schedule: "*/5 * * * *", prompt: "Check canary ring qualification" },
    ],
    usage_latest: {
      model: "claude-opus-4-7",
      effort: "high",
      context_tokens: 130_000,
      context_window: 1_000_000,
      compaction_threshold: 500_000,
      used_percent: 13,
      cost_usd: 53.89,
      cumulative_duration_ms: 28_860_000,
      output_tokens: 2_700,
      thinking_tokens: 4_100,
      rate_limits: [{ kind: "5h", percent_used: 32 }],
      at: now,
      label: "opus 4.7 · 126k in · 27 out",
    },
    session_state: makeSessionState({
      working_set: "open",
      activity: {
        state: "executing",
        raw_kind: "running",
        tool: "Bash",
        source: "claude_hook",
        observed_at: now,
        valid_until: "2026-04-15T16:26:35Z",
      },
      delegation: {
        state: "pending",
        count: 9,
        kinds: { agent: 3, shell: 2, monitor: 4 },
        source: "claude_hook",
        observed_at: now,
        valid_until: "2026-04-15T16:26:35Z",
        items: [
          {
            id: "agent-a101",
            kind: "agent",
            status: "waiting",
            agent_type: "general-purpose",
            description: "Waiting on Claude terminal-truth output",
            started_at: "2026-04-15T15:18:37Z",
            session_id: "child-session-a101",
            spawn_depth: 1,
            native_progress: {
              status: "waiting",
              last_intent: "Waiting for terminal-truth gate on bench",
              tokens: 194_200,
              duration_ms: 3_203_000,
            },
          },
          {
            id: "agent-a102",
            kind: "agent",
            status: "running",
            agent_type: "Explore",
            description: "Inspect Rust parser subagent meta.json",
            parent_agent_id: "agent-a101",
            spawn_depth: 2,
            started_at: "2026-04-15T15:41:00Z",
            session_id: "child-session-a102",
            native_progress: {
              status: "running",
              current_tool: "Grep",
              last_intent: "Scanning engine/src/pipeline/parser.rs",
              tokens: 116_500,
              duration_ms: 1_818_000,
              tool_count: 14,
            },
          },
          {
            id: "agent-a103",
            kind: "agent",
            status: "running",
            agent_type: "general-purpose",
            is_fork: true,
            description: "Rebasing and checking push readiness",
            started_at: "2026-04-15T15:43:50Z",
            session_id: "child-session-a103",
            native_progress: {
              status: "running",
              current_tool: "Bash",
              last_intent: "Running make validate on rebase",
              tokens: 223_400,
              duration_ms: 1_690_000,
              tool_count: 9,
            },
          },
          {
            id: "shell-s1",
            kind: "shell",
            status: "running",
            description: "make test-frontend watch runner",
            started_at: "2026-04-15T16:04:00Z",
            native_progress: { status: "running", duration_ms: 480_000 },
          },
          {
            id: "shell-s2",
            kind: "shell",
            status: "running",
            description: "cargo test --manifest-path engine/Cargo.toml",
            started_at: "2026-04-15T16:07:00Z",
            native_progress: { status: "running", duration_ms: 300_000 },
          },
          {
            id: "mon-1",
            kind: "monitor",
            status: "running",
            description: "Watch hosted-live-qa workflow",
            started_at: "2026-04-15T16:00:00Z",
          },
          {
            id: "mon-2",
            kind: "monitor",
            status: "running",
            description: "Tail canary ring promotion",
            started_at: "2026-04-15T16:02:00Z",
          },
          {
            id: "mon-3",
            kind: "monitor",
            status: "running",
            description: "Poll bench test session",
            started_at: "2026-04-15T16:03:00Z",
          },
          {
            id: "mon-4",
            kind: "monitor",
            status: "running",
            description: "Monitor cube disk headroom",
            started_at: "2026-04-15T16:05:00Z",
          },
        ],
      },
      presentation: {
        primary: { key: "executing", label: "Running a command", tone: "running", observed_at: now },
        access: { key: "live_control", label: "Live control", tone: "live", observed_at: now },
        transcript: null,
      },
    }),
  });

  const subagents: JsonObject[] = [
    {
      session_id: "child-session-a101",
      provider_session_id: "agent-a101",
      parent_session_id: sessionId,
      parent_agent_id: null,
      provider: "claude",
      parent_tool_call_id: "fid-agent-call",
      run_id: null,
      agent_type: "general-purpose",
      description: "Audit terminal-truth bench failures",
      model: "claude-sonnet-4-6",
      is_fork: false,
      spawn_depth: 1,
      finished: false,
      live_status: "waiting",
      duration_ms: 3_203_000,
      total_tokens: 194_200,
      started_at: "2026-04-15T15:18:37Z",
      ended_at: null,
      user_messages: 1,
      assistant_messages: 6,
      tool_calls: 19,
      title: "Audit terminal-truth bench failures",
      first_user_message_preview: "Inspect Claude terminal-truth prompt mismatch on bench",
      last_visible_text_preview: null,
    },
    {
      session_id: "child-session-a102",
      provider_session_id: "agent-a102",
      parent_session_id: "child-session-a101",
      parent_agent_id: "a101",
      provider: "claude",
      parent_tool_call_id: "child-read-call",
      run_id: null,
      agent_type: "Explore",
      description: "Inspect parser subagent meta.json loader",
      model: "claude-haiku-4-5",
      is_fork: false,
      spawn_depth: 2,
      finished: false,
      live_status: "running",
      duration_ms: 1_818_000,
      total_tokens: 116_500,
      started_at: "2026-04-15T15:41:00Z",
      ended_at: null,
      user_messages: 1,
      assistant_messages: 4,
      tool_calls: 14,
      title: "Inspect parser subagent meta.json loader",
      first_user_message_preview: null,
      last_visible_text_preview: null,
    },
    {
      session_id: "child-session-a100",
      provider_session_id: "agent-a100",
      provider: "claude",
      environment: "cinder",
      project: "longhouse",
      device_id: "cinder",
      cwd: "/Users/example/git/zerg/longhouse",
      git_branch: "claude-fidelity",
      started_at: "2026-04-15T16:05:10Z",
      ended_at: "2026-04-15T16:08:12Z",
      user_messages: 1,
      assistant_messages: 3,
      tool_calls: 9,
      title: "Audit parser fidelity",
      finished: true,
      last_activity_at: "2026-04-15T16:08:12Z",
      first_user_message_preview: null,
      last_visible_text_preview: null,
    },
  ];

  let nextId = 9000;
  const at = (hhmmss: string) => `2026-04-15T${hhmmss}Z`;
  const events: AgentEvent[] = [
    makeEvent(nextId++, "user", at("16:02:00"), {
      content_text: "What should we check before rolling out the new parser?",
    }),
    makeEvent(nextId++, "assistant", at("16:02:30"), {
      content_text: [
        "I’ll check how an agent moves from the first tool call to its final result. The child transcript can arrive after the parent announces the work.",
        "## Reading the timeline",
        "The first check compares the task ID from the parent with the child’s transcript. The next compares the result with the final message. A parent may finish speaking while several children are still working.",
        "## Reviewing the result",
        "The session should keep the delegation visible while you read earlier messages. The assignment stays attached to its original tool call. The latest update belongs with the worker.",
        "I’ll also test a long-running task, an interrupted task, and a task that finishes before its transcript reaches the server. Each should retain its own result.",
      ].join("\n\n"),
    }),
    makeEvent(nextId++, "user", at("16:08:00"), {
      content_text: "Audit Claude fidelity gaps across backend and clients and land them cleanly.",
    }),
    makeEvent(nextId++, "system", at("16:08:04"), {
      interaction_kind: "provider_reasoning",
      content_text: "Thinking:\n[Reasoning withheld]",
      reasoning_withheld: true,
    } as Partial<AgentEvent>),
    makeEvent(nextId++, "assistant", at("16:08:10"), {
      content_text: "Launching verification workers against the bench harness and parser meta files.",
      message_phase: "commentary",
    } as Partial<AgentEvent>),
    makeEvent(nextId++, "assistant", at("16:08:15"), {
      tool_name: "Agent",
      tool_input_json: {
        description: "Audit terminal-truth bench failures",
        subagent_type: "general-purpose",
        prompt: "Inspect why Claude prompt waits fail on bench",
      },
      tool_call_id: "fid-agent-call",
      tool_intent: "Launch terminal-truth audit worker", tool_intent_source: "authored",
    } as Partial<AgentEvent>),
    makeEvent(nextId++, "tool", at("16:09:10"), {
      tool_name: "Agent",
      tool_output_text: "Background agent launched (agentId: a101)",
      tool_call_id: "fid-agent-call",
    }),
    makeEvent(nextId++, "system", at("16:09:12"), {
      interaction_kind: "provider_notification",
      content_text: "Waiting for 3 background agents to finish",
      waiting_background_agents: 3,
    } as Partial<AgentEvent>),
    makeEvent(nextId++, "system", at("16:09:40"), {
      interaction_kind: "provider_notification",
      content_text: 'Agent "Laptop release and TestFlight" completed',
      task_notification: {
        task_id: "a100",
        status: "completed",
        summary: 'Agent "Laptop release and TestFlight" completed',
        duration_ms: 1613000,
        subagent_tokens: 94200,
        tool_uses: 18,
        note: "TestFlight build queued",
        result: "Uploaded internal TestFlight build 0.1.81 without warnings.",
      },
    } as Partial<AgentEvent>),
    makeEvent(nextId++, "system", at("16:09:50"), {
      interaction_kind: "provider_notification",
      content_text: 'Background command "for i in $(seq 1 9); do s=$(gh run view 47703970893 -R cipher982/longhouse --json status -q .status); [ "$s" = completed ] &amp;&amp; break; sleep 60; done" completed (exit code 0)',
      task_notification: {
        task_id: "b4pdwhypv",
        status: "completed",
        summary: 'Background command "for i in $(seq 1 9); do s=$(gh run view 47703970893 -R cipher982/longhouse --json status -q .status); [ "$s" = completed ] &amp;&amp; break; sleep 60; done" completed (exit code 0)',
      },
    } as Partial<AgentEvent>),
    makeEvent(nextId++, "system", at("16:10:00"), {
      interaction_kind: "provider_notification",
      content_text: "API error (retry 1/4): Overloaded",
      api_error: {
        retry_attempt: 1,
        max_retries: 4,
        status_code: 529,
        retry_in_ms: 4000,
        error: "Overloaded",
        details: "Anthropic edge returned transient 529; retrying automatically.",
      },
    } as Partial<AgentEvent>),
    makeEvent(nextId++, "system", at("16:10:15"), {
      interaction_kind: "compaction_boundary",
      content_text: "Context microcompacted",
      compaction: { key: "mc-1", part: "marker", kind: "micro", trigger: "auto", tokens_saved: 14_200 },
    } as Partial<AgentEvent>),
    makeEvent(nextId++, "assistant", at("16:11:40"), {
      content_text: "All 3 background workers report clean parity; waiting on final bench log stream.",
      message_phase: "final_answer",
      turn_end: {
        duration_ms: 220_000,
        ended_at: at("16:11:40"),
        message_count: 10,
        outcome: "completed",
        pending_background_agents: 3,
        stop_hook_summary: "Stop hook passed",
      },
    } as Partial<AgentEvent>),
  ];

  const items = events.map((event) => projectionEvent(event, sessionId));
  fixture.projection = { ...fixture.projection, items, total: items.length };
  fixture.workspace = { ...fixture.workspace, session: fixture.session, projection: fixture.projection };
  fixture.thread = { ...fixture.thread, sessions: [fixture.session] };
  fixture.workspace.thread = fixture.thread;
  fixture.subagents = subagents;
  return fixture;
}

/**
 * A Console turn waiting on its own background work: Antigravity on cube-ws
 * started two commands and a task and waits on all three (`blocks_parent`).
 * The NOW line says the wait once, with how long the oldest piece has run;
 * the background trigger beside it adds only Show. Invented content.
 */
export function buildSessionWaitingOnWorkFixture(): SessionDetailFixture {
  const fixture = buildSessionConsoleRunningFixture();
  const sessionId = fixture.session.id;
  const at = (time: string) => `2026-04-15T${time}Z`;
  fixture.session.provider = "antigravity";
  fixture.session.project = "driving";
  fixture.session.device_id = "cube-ws";
  fixture.session.home_label = "cube-ws";
  fixture.session.cwd = "/home/example/git/driving";
  fixture.session.worktree = null;
  fixture.session.git_branch = null;
  fixture.session.git_repo = null;
  fixture.session.recap = null;
  fixture.session.selected_model = "gemini-4-neon";
  fixture.session.selected_effort = "xhigh";
  fixture.session.permission_mode = "bypassPermissions";
  fixture.session.summary_title = "Unified world model for tablet and driving";
  fixture.session.timeline_title = "Unified world model for tablet and driving";
  fixture.session.provider_title = "Unified world model for tablet and driving";
  fixture.session.control = { ...(fixture.session.control as JsonObject), device_id: "cube-ws" };
  fixture.session.capabilities = { ...(fixture.session.capabilities as JsonObject), target_machine_name: "cube-ws" };
  fixture.session.usage_latest = {
    model: "gemini-4-neon",
    effort: "xhigh",
    context_tokens: 323_000,
    at: at("16:11:00"),
    label: "gemini-4-neon · xhigh · 323k ctx",
  } as JsonObject;
  const state = fixture.session.session_state as JsonObject;
  fixture.session.session_state = {
    ...state,
    mode: "console",
    activity: {
      state: "executing",
      raw_kind: "running",
      tool: "command_status",
      source: "antigravity_hook",
      observed_at: at("16:11:50"),
      valid_until: at("16:40:00"),
    },
    turn: { started_at: at("15:56:00"), active_call_count: 0, lead_call: null },
    delegation: {
      state: "pending",
      count: 3,
      kinds: { shell: 2, task: 1 },
      blocks_parent: true,
      summary: "2 commands, 1 task running",
      source: "transcript",
      observed_at: at("16:11:50"),
      valid_until: at("16:40:00"),
      items: [
        { id: "task-10830", kind: "shell", status: "running", description: "Fetch completed bridge runs from cube", started_at: at("15:56:55") },
        { id: "task-10846", kind: "shell", status: "running", description: "Replay the tablet sweep at three temperatures", started_at: at("15:58:10") },
        { id: "task-10851", kind: "task", status: "running", description: "Survey 2026 world-model papers", started_at: at("15:59:30") },
      ],
      recent_items: [],
    },
    presentation: {
      ...(state.presentation as JsonObject),
      primary: { key: "delegated_work", label: "Waiting on 2 commands · 1 task", tone: "running", observed_at: at("16:11:50") },
      signal: { state: "working", valid_until: at("16:40:00") },
    },
  };
  const events: AgentEvent[] = [
    makeEvent(9701, "user", at("15:56:00"), {
      content_text:
        "Parallelize across a few temperatures and keep seeing what you can do with our design, specifically for the generic vision policy.\n\n" +
        "In parallel, start a survey of other people's papers on this topic: do the results all happen to work on one model family, or do they break on one particular thing like vision or self-driving?",
    }),
    makeEvent(9702, "system", at("15:56:20"), {
      interaction_kind: "provider_reasoning",
      content_text:
        "Thinking:\nStart the bridge fetch and the temperature sweep as background commands, hand the paper survey to a task, then wait on all three before answering.",
    }),
    makeEvent(9703, "assistant", at("15:56:55"), {
      tool_name: "run_command",
      tool_input_json: { CommandLine: "ssh cube ./bridge/fetch_runs.sh --completed" },
      tool_call_id: "wait-fetch",
      tool_intent: "Fetch completed bridge runs from cube",
    }),
    makeEvent(9704, "tool", at("15:56:56"), {
      tool_name: "run_command",
      tool_output_text: "Tool is running as a background task with task id: task-10830",
      tool_call_id: "wait-fetch",
    }),
    makeEvent(9705, "assistant", at("15:57:30"), {
      tool_name: "command_status",
      tool_input_json: { CommandId: "task-10830" },
      tool_call_id: "wait-check-1",
      tool_intent: "Check task-10830",
    }),
    makeEvent(9706, "tool", at("15:57:31"), { tool_name: "command_status", tool_output_text: "running", tool_call_id: "wait-check-1" }),
  ];
  const items = events.map((event) => projectionEvent(event, sessionId));
  fixture.projection = { ...fixture.projection, items, total: items.length };
  fixture.session.last_activity_at = at("16:11:50");
  fixture.session.timeline_anchor_at = at("16:11:50");
  fixture.thread = { ...fixture.thread, sessions: [fixture.session] };
  fixture.workspace = { ...fixture.workspace, session: fixture.session, projection: fixture.projection, thread: fixture.thread };
  return fixture;
}

interface FixtureAgent {
  id: string;
  title: string;
  started: string;
  calls: number;
  ended?: string;
  failed?: boolean;
  waitingOn?: Record<string, number>;
  /** What it thinks and does, oldest first; the last call of a live one still runs. */
  work: Array<{ thought: string } | { call: string; tool?: string; seconds?: number; failed?: boolean; background?: boolean }>;
  report?: string;
}

const THREE_AGENTS: FixtureAgent[] = [
  {
    id: "a1", title: "Importer Test Writer", started: "15:57:10", calls: 41, waitingOn: { shell: 1 },
    work: [
      { call: "Read the CSV importer", tool: "read_file", seconds: 1 },
      { call: "List the sample files", seconds: 1 },
      { thought: "The CSV path has tests for quoting but none for a byte order mark, and the fixture list says two customers send one. I will write that case first, then the empty file." },
      { call: "Write test_bom_header", tool: "write_to_file", seconds: 2 },
      { call: "Run the new test alone", seconds: 14, failed: true },
      { call: "Strip the byte order mark before parsing", tool: "replace_file_content", seconds: 1 },
      { call: "Run the importer tests", background: true },
    ],
  },
  {
    id: "a2", title: "Search Index Auditor", started: "15:57:12", calls: 23,
    work: [
      { call: "Find every caller of search_index", tool: "grep_search", seconds: 1 },
      { thought: "Three callers build their own query string, so the cache key never matches. Checking whether the shared helper covers them." },
      { call: "Read the shared query helper", tool: "read_file", seconds: 1 },
      { call: "Count cache misses in the last run", seconds: 6 },
      { call: "Read search_index.py", tool: "read_file" },
    ],
  },
  {
    id: "a3", title: "Changelog Drafter", started: "15:57:14", calls: 12, ended: "16:09:40",
    work: [
      { call: "List commits since the last release", seconds: 2 },
      { thought: "Grouping the entries by what a reader would notice." },
      { call: "Write the draft", tool: "write_to_file", seconds: 1 },
    ],
    report: "The draft has 14 entries in three groups. Two commits have no description, so I listed them as open questions at the end.",
  },
];

const CROWD: FixtureAgent[] = [
  ["Importer Test Writer", "Run the importer tests"], ["Search Index Auditor", "Read search_index.py"], ["Changelog Drafter", ""],
  ["Billing Copy Checker", "Compare the plan page with the invoice"], ["Icon Size Sweep", "Render every icon at 16 px"], ["Slow Query Finder", "Explain the notes listing query"],
  ["Translation Gap Finder", ""], ["Onboarding Walkthrough", "Open the first-run page"], ["Backup Restore Drill", "Restore last night's copy"],
  ["Dependency Reader", "Read the lockfile"], ["Keyboard Path Tester", "Tab through the editor"], ["Error Message Reviewer", ""],
].map(([title, step], index) => ({
  id: `c${index + 1}`, title, started: `15:57:${10 + index}`, calls: 9 + ((index * 17) % 60),
  ...(step ? {} : { ended: "16:08:20", report: "Nothing in the way of the release. Two small things are in the notes." }),
  ...(index === 0 ? { waitingOn: { shell: 1 } } : {}),
  work: step ? [{ call: "Read the brief", seconds: 1 }, { call: step }] : [{ call: "Write the notes", seconds: 1 }],
}));

function agentTranscript(agent: FixtureAgent, index: number, now: number): AgentSessionProjectionItem[] {
  const sessionId = `child-${agent.id}`;
  const first = 20_000 + index * 200;
  // Spread its work over the last minutes, newest just now.
  const stamp = (stepsLeft: number) => new Date((agent.ended ? Date.parse(`2026-04-15T${agent.ended}Z`) : now) - 9_000 - stepsLeft * 21_000).toISOString();
  const events = agent.work.flatMap((step, at): AgentEvent[] => {
    const time = stamp(agent.work.length - 1 - at);
    if ("thought" in step) {
      return [makeEvent(first + at * 2, "system", time, { interaction_kind: "provider_reasoning", content_text: step.thought })];
    }
    const id = `${agent.id}-${at}`;
    const isRunning = step.seconds === undefined && !step.background;
    const call = makeEvent(first + at * 2, "assistant", time, {
      tool_name: step.tool ?? "run_command",
      tool_input_json: step.tool ? { AbsolutePath: "/home/example/git/notes-app/search_index.py" } : { CommandLine: "make test" },
      tool_call_id: id,
      tool_intent: step.call,
      tool_intent_source: "authored",
      ...(isRunning ? { tool_call_state: "running" } : {}),
      ...(step.background ? { background_task_id: "task-9" } : {}),
    });
    if (isRunning) return [call];
    return [call, makeEvent(first + at * 2 + 1, "tool", new Date(Date.parse(time) + (step.seconds ?? 0) * 1_000).toISOString(), {
      tool_name: step.tool ?? "run_command",
      tool_output_text: step.failed ? "1 failed" : "ok",
      tool_call_id: id,
      tool_call_state: step.failed ? "failed" : "completed",
    })];
  });
  if (agent.report) events.push(makeEvent(first + 199, "assistant", stamp(0), { content_text: agent.report }));
  return events.map((event) => projectionEvent(event, sessionId));
}

/**
 * A turn that handed its work to subagents: some are back, the rest still run
 * and the parent waits on them. The live ones branch off under the transcript,
 * each with the end of its own; a `crowd` of twelve gets one line each.
 * Invented content.
 */
export function buildSessionSubagentsFixture(size: "three" | "crowd" = "three"): SessionDetailFixture {
  const agents = size === "crowd" ? CROWD : THREE_AGENTS;
  const now = Date.parse("2026-04-15T16:12:00Z");
  const fixture = buildSessionWaitingOnWorkFixture();
  const sessionId = fixture.session.id;
  fixture.session.summary_title = "Prepare the Friday release";
  fixture.session.timeline_title = "Prepare the Friday release";
  fixture.session.provider_title = "Prepare the Friday release";
  fixture.session.project = "notes-app";
  fixture.session.cwd = "/home/example/git/notes-app";
  const at = (time: string) => `2026-04-15T${time}Z`;
  const live = agents.filter((agent) => !agent.ended);
  const state = fixture.session.session_state as JsonObject;
  fixture.session.session_state = {
    ...state,
    delegation: {
      ...(state.delegation as JsonObject),
      count: live.length,
      kinds: { subagent: live.length },
      summary: `${live.length} subagents running`,
      items: live.map((agent) => ({
        id: agent.id,
        kind: "subagent",
        status: "running",
        description: agent.title,
        session_id: `child-${agent.id}`,
        started_at: at(agent.started),
        native_progress: { status: "running", tool_count: agent.calls, observed_at: at("16:11:50") },
      })),
    },
    presentation: {
      ...(state.presentation as JsonObject),
      primary: { key: "delegated_work", label: `Waiting on ${live.length} subagents`, tone: "running", observed_at: at("16:11:50") },
    },
  };
  fixture.subagents = agents.map((agent) => ({
    session_id: `child-${agent.id}`,
    provider_session_id: agent.id,
    parent_session_id: sessionId,
    parent_tool_call_id: `launch-${agent.id}`,
    provider: "antigravity",
    run_id: null,
    description: agent.title,
    model: "gemini-4-neon",
    finished: Boolean(agent.ended),
    live_status: agent.ended ? null : "running",
    started_at: at(agent.started),
    ended_at: agent.ended ? at(agent.ended) : null,
    last_activity_at: at(agent.ended ?? "16:11:50"),
    duration_ms: agent.ended ? 746_000 : null,
    user_messages: 1,
    assistant_messages: 4,
    tool_calls: agent.calls,
    title: agent.title,
    first_user_message_preview: null,
    last_visible_text_preview: agent.report ?? null,
    metadata: agent.waitingOn ? { waiting_on: agent.waitingOn } : {},
  }));
  fixture.workerTranscripts = Object.fromEntries(agents.map((agent, index) => [`child-${agent.id}`, agentTranscript(agent, index, now)]));
  const events: AgentEvent[] = [
    makeEvent(9801, "user", at("15:56:00"), {
      content_text: "The release is on Friday. What can we get done in parallel?",
    }),
    ...agents.flatMap((agent, index) => [
      makeEvent(9802 + index * 2, "assistant", at(agent.started), {
        tool_name: "invoke_subagent",
        tool_input_json: { role: agent.title, prompt: `You are the ${agent.title}.` },
        tool_call_id: `launch-${agent.id}`,
        tool_intent: agent.title,
      }),
      makeEvent(9803 + index * 2, "tool", at(agent.started), {
        tool_name: "invoke_subagent",
        tool_output_text: "Launched successfully.",
        tool_call_id: `launch-${agent.id}`,
      }),
    ]),
    makeEvent(9890, "assistant", at("15:58:30"), {
      content_text: [
        `I started ${agents.length === 3 ? "three" : "twelve"} agents${agents.length === 3 ? ":" : ". The three that matter most:"}`,
        "1. **Importer tests:** cover the two file formats that have none.\n2. **Search index:** read `search_index.py` for queries that skip the cache.\n3. **Changelog:** draft the entries since the last release.",
        "I will put the results together when they are back.",
      ].join("\n\n"),
    }),
  ];
  const items = events.map((event) => projectionEvent(event, sessionId));
  fixture.projection = { ...fixture.projection, items, total: items.length };
  fixture.workspace = { ...fixture.workspace, session: fixture.session, projection: fixture.projection };
  return fixture;
}
