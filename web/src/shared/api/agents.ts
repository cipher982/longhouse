/**
 * Browser timeline/session archive API service functions.
 *
 * These routes back the cookie-authenticated browser session archive UI.
 * Device-token ingest and machine workflows stay on `/api/agents/*`.
 */

import { ApiError, buildUrl, request } from "./base";
import { hydrateLiteProjection, hydrateLiteWorkspace } from "./liteTranscript";
import type { InputCommandResponse, QueuedInputSummary } from "./sessionChat";
import type { components } from "@/generated/openapi-types";
import {
  observeHostLifecycle,
  observeHostLinkConnected,
  type HostLifecycle,
  type RuntimeAdmission,
} from "@/shared/hostLink/store";

const TIMELINE_API_PREFIX = "/timeline";
const TIMELINE_SESSIONS_PREFIX = `${TIMELINE_API_PREFIX}/sessions`;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

export interface SessionChecklistItem {
  id?: string | null;
  title: string;
  status: string;
  active_title?: string | null;
  group?: string | null;
}

export interface SessionChecklist {
  items: SessionChecklistItem[];
  counts: {
    total: number;
    done: number;
    in_progress?: number;
  };
  current_title?: string | null;
  updated_at: string;
  provider_tool?: string | null;
  explanation?: string | null;
  truncated?: boolean;
  state: "active" | "complete" | "stale" | (string & {});
}

export interface SessionGoal {
  objective: string;
  status: string;
  at: string;
  tokens_used?: number | null;
  token_budget?: number | null;
  time_used_seconds?: number | null;
}

export interface AgentSession {
  preference_version?: string | null;
  /** Canonical source classification when the ingest path supplied one. */
  origin_kind?: string | null;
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
  timeline_anchor_at?: string | null;
  runtime_phase?: string | null;
  phase_started_at?: string | null;
  last_progress_at?: string | null;
  runtime_source?: string | null;
  terminal_state?: string | null;
  runtime_version?: number | null;
  status?: AgentSessionStatus | null;
  presence_state?: PresenceState | null;
  presence_tool?: string | null;
  presence_updated_at?: string | null;
  last_live_at?: string | null;
  display_phase?: string | null;
  active_tool?: string | null;
  confidence?: string | null;
  session_state: SessionStateFacts;
  runtime_display: SessionRuntimeDisplay;
  timeline_card: TimelineCardPresentation;
  transcript_preview?: SessionTranscriptPreview | null;
  user_messages: number;
  assistant_messages: number;
  tool_calls: number;
  summary: string | null;
  summary_title: string | null;
  /** Frozen, write-once headline; stable across the session's life. */
  anchor_title?: string | null;
  /** The provider's latest away recap, when it wrote one. */
  recap?: { text: string; at: string } | null;
  /** The goal the provider is working toward in goal mode (OMP `/goal`); absent when none is running. */
  goal?: SessionGoal | null;
  /** Host machine transcript sync warning when output may lag live activity. */
  sync_warning?: {
    status: string;
    device_id: string;
    headline: string;
    detail?: string | null;
  } | null;
  /** Current agent-maintained task checklist projected from transcript facts. */
  checklist?: SessionChecklist | null;
  /** The most recent turn the provider reported as finished. */
  last_turn?: AgentSessionLastTurn | null;
  /** Model, effort and context size from the provider's last model response (step). */
  usage_latest?: {
    model?: string | null;
    model_label?: string | null;
    upstream_provider?: string | null;
    effort?: string | null;
    context_tokens: number;
    /** The model's context window when the provider reports it (Codex does). */
    context_window?: number | null;
    /** How context_window was resolved: native provider telemetry or derived lookup. */
    context_window_source?: "native" | "derived" | null;
    /** Provider auto-compaction token threshold when natively reported, distinct from context_window. */
    compaction_threshold?: number | null;
    output_tokens: number;
    thinking_tokens?: number | null;
    used_percent?: number | null;
    cost_usd?: number | null;
    cumulative_duration_ms?: number | null;
    rate_limits?: SessionRateLimit[] | null;
    at: string;
    /** The model/context line every client renders verbatim: "opus 5 · high · 501k ctx". */
    label: string;
  } | null;
  permission_mode?: string | null;
  provider_title?: string | null;
  worktree?: SessionWorktree | null;
  session_crons?: SessionCron[];
  pending_background_agent_count?: number;
  /** Server-resolved headline to render verbatim (no client fallback ladder). */
  timeline_title?: string | null;
  /** Where the headline came from: ai | provider | prompt | project. */
  title_source?: string | null;
  summary_status?:
    | "ready"
    | "pending"
    | "failed"
    | "unavailable"
    | (string & {})
    | null;
  first_user_message: string | null;
  match_event_id?: AgentEventId | null;
  match_snippet?: string | null;
  match_role?: string | null;
  match_score?: number | null;
  thread_root_session_id: string;
  thread_head_session_id: string;
  thread_continuation_count: number;
  continued_from_session_id: string | null;
  continuation_kind: string | null;
  origin_label: string | null;
  /** Server-written warning: the session's machine reports its provider signed out. Advice; sending stays allowed. */
  provider_sign_in_notice?: string | null;
  home_label: string | null;
  branched_from_event_id: number | null;
  is_writable_head: boolean;
  control?: SessionControl | null;
  capabilities?: SessionCapabilities | null;
  user_hidden_from_timeline?: boolean;
  hidden_from_default_timeline?: boolean;
  execution_lifetime?: "one_shot" | "live_control" | null;
  launch_actor?: string | null;
  launch_surface?: string | null;
  /** Model selected for Console turns; distinct from observed usage_latest.model. */
  selected_model?: string | null;
  /** Reasoning effort Longhouse launched this Console session with; distinct from observed usage_latest.effort. */
  selected_effort?: string | null;
  is_sidechain?: boolean;
}

export type SessionStateFacts = components["schemas"]["SessionStateFacts"];

export interface SessionTranscriptPreview {
  event_id: number;
  text: string;
  role?: string;
  /**
   * What the live item is. Absent on older servers: `tool` when `tool_name`
   * is set, else `reply`. `thinking` arrives only on a stream that asked for it
   * (`preview_kinds=thinking`) and is never part of a workspace response.
   */
  kind?: "reply" | "thinking" | "tool" | "subagent" | null;
  tool_name: string | null;
  /** Provider-native tool input; free-form tools may emit a JSON string. */
  tool_input_json?: unknown;
  tool_output_text?: string | null;
  tool_call_id?: string | null;
  tool_call_state?: "running" | "completed" | "dropped" | "failed" | null;
  /** Served call text, the same fields a durable event carries. */
  tool_intent?: string | null;
  tool_intent_source?: "authored" | "derived" | null;
  tool_target?: string | null;
  event_origin: string;
  timestamp?: string | null;
  is_provisional: boolean;
  is_complete: boolean;
  content_cursor?: string | null;
  is_stale: boolean;
  stale_reason?:
    | "freshness_window_expired"
    | "missing_preview_timestamp"
    | "superseded_by_durable"
    | null;
}

export type AgentEventMediaRef = components["schemas"]["EventMediaRefResponse"];
export type SessionPauseQuestionOption =
  components["schemas"]["SessionPauseQuestionOptionResponse"];
export type SessionPauseQuestion =
  components["schemas"]["SessionPauseQuestionResponse"];
export type SessionPauseRequest =
  components["schemas"]["SessionPauseRequestProjectionResponse"];
export type PauseRequestResponseRequest =
  components["schemas"]["PauseRequestResponseRequest"];
export type PauseRequestResponseResponse =
  components["schemas"]["PauseRequestResponseResponse"];

export type SessionRuntimeDisplay =
  components["schemas"]["SessionRuntimeDisplayResponse"];

export interface TimelineBadgePresentation {
  label: string;
  tone:
    | "neutral"
    | "inactive"
    | "active"
    | "thinking"
    | "running"
    | "blocked"
    | "stalled"
    | "idle"
    | "closed"
    | (string & {});
}

export interface TimelineStatusPresentation extends TimelineBadgePresentation {
  seen_at: string | null;
  seen_at_prefix: string;
}

export interface TimelineCardPresentation {
  ownership: TimelineBadgePresentation;
  status: TimelineStatusPresentation;
  border_tone:
    | "inactive"
    | "active"
    | "thinking"
    | "running"
    | "blocked"
    | "stalled"
    | "idle"
    | "closed"
    | (string & {});
}

export interface SessionControl {
  device_id: string | null;
  attach_command?: string | null;
}

export type SendDisabledReason =
  | "session_closed"
  | "control_offline"
  | "input_not_supported"
  | "read_only";

export interface SessionCapabilities {
  live_control_available: boolean;
  host_reattach_available: boolean;
  reply_to_live_session_available: boolean;
  can_follow_up?: boolean;
  can_steer_active_turn?: boolean;
  display_label?: string;
  display_detail?: string;
  display_tone?: "success" | "warning" | "neutral" | (string & {});
  input_mode?: "live" | "offline" | "read_only" | (string & {});
  default_input_intent?: "auto" | "steer" | "follow_up" | "none" | (string & {});
  composer_enabled?: boolean;
  composer_placeholder?: string;
  target_machine_name?: string | null;
  target_machine_online?: boolean | null;
  continuation_escalates_approval?: boolean;
  composer_disabled_reason?: string | null;
  send_disabled_reason?: SendDisabledReason | null;
  control_label?:
    | "live"
    | "reattach"
    | "console"
    | "search-only"
    | "imported"
    | null;
  observe_only?: boolean;
  search_only?: boolean;
  staleness_reason?: string | null;
  can_send_input?: boolean;
  can_interrupt?: boolean;
  can_terminate?: boolean;
  can_tail_output?: boolean;
  can_resume?: boolean;
  turn_state?: "idle" | "queued" | "starting" | "active" | "draining";
  can_start_turn?: boolean;
  can_interrupt_active_turn?: boolean;
  /**
   * True when this session accepts image attachments on input. The server
   * derives this from the provider/mode capability table.
   */
  attach_images?: boolean;

}

export interface SessionResumeIntent {
  session_id: string;
  provider: string;
  machine_id: string | null;
  machine_label: string | null;
  cwd: string | null;
  available: boolean;
  reason: string | null;
  argv: string[];
  command: string | null;
  handoff: "terminal_command";
}

export interface TimelineSessionCard {
  thread_id: string;
  timeline_anchor_at: string | null;
  head: AgentSession;
  continuation_count: number;
  started_origin_label: string | null;
  head_origin_label: string | null;
}

export interface TimelineSessionsListResponse {
  sessions: TimelineSessionCard[];
  total: number;
  has_real_sessions: boolean;
  /** Retrieval lanes that actually ran. A search answer names what produced it. */
  lanes?: ("lexical" | "dense")[];
  /** Lanes that were requested and could not run; their results are missing. */
  degraded?: SearchLaneFailure[];
  /** Scope and freshness of the lexical index that was searched. */
  coverage?: MachineSearchCoverage | null;
  query_grouping_mode?: "grouped_results";
  query_grouping_has_more?: boolean;
  query_grouping_source_count?: number;
}

export interface MachineSearchCoverage {
  indexed_sessions: number;
  expected_sessions: number;
  complete: boolean;
  lagging_sessions: number;
  /** Indexing waits because the workspace is near its storage limit. */
  paused?: boolean;
}

export interface AgentSessionThreadResponse {
  root_session_id: string;
  head_session_id: string;
  sessions: AgentSession[];
}

export interface AgentSessionTranscriptAction {
  id: string;
  kind: "turn_interrupted" | string;
  provider?: string | null;
  source:
    | "user"
    | "remote_control"
    | "provider"
    | "system"
    | "unknown"
    | string;
  provider_reason?: string | null;
  event_id?: number | null;
}

export interface AgentSessionProjectionItem {
  kind: "event" | "seam" | "action" | "input";
  session_id: string;
  timestamp: string;
  event?: AgentEvent | null;
  action?: AgentSessionTranscriptAction | null;
  /**
   * A Longhouse input (a send, steer, follow-up or wake) the transcript does
   * not show yet, as the server placed it (`inputs=rows`): `anchored` stands
   * where it sits in `items`, after the rows the server had when it took the
   * input; `tail` waits after every row, live ones included.
   */
  input?: QueuedInputSummary | null;
  placement?: "anchored" | "tail" | null;
  continued_from_session_id?: string | null;
  continuation_kind?: string | null;
  origin_label?: string | null;
  parent_origin_label?: string | null;
  parent_continuation_kind?: string | null;
  branched_from_event_id?: number | null;
}

export interface AgentSessionProjectionResponse {
  root_session_id: string;
  focus_session_id: string;
  head_session_id: string;
  path_session_ids: string[];
  items: AgentSessionProjectionItem[];
  total: number;
  page_offset?: number;
  branch_mode?: "head" | "all";
  abandoned_events?: number;
  generation_id?: string | null;
  next_cursor?: string | null;
  has_more?: boolean;
  /**
   * The served render revision this page's rows are at least as new as (the
   * commit that last changed the rendered rows). The client reads again only
   * when the server reports a newer one.
   */
  transcript_revision?: number | null;
  /**
   * The catalog commit this page's input rows were read at (`inputs=rows`).
   * Larger is newer; it orders two reads at one transcript revision, whose
   * rows match but whose inputs may not. Absent when unknown.
   */
  inputs_seq?: number | null;
  /**
   * A fingerprint of the receipts this page's input rows were drawn from
   * (`inputs=rows`). Equal fingerprints mean unchanged receipts; the
   * workspace stream's attach reports the current one.
   */
  inputs_sig?: string;
  /**
   * Client-only, never served: the inputs_seq this page's inputs must reach.
   * Set when a newer transcript read brought inputs read before ones the page
   * showed; the client reads again until a page reaches it.
   */
  inputs_owed_seq?: number;
}

export interface AgentSessionWorkspaceRevision {
  latest_event_id?: AgentEventId | null;
  latest_session_updated_at?: string | null;
  latest_runtime_signal_at?: string | null;
  runtime_version_sum?: number;
  pause_request_count?: number;
  pause_request_fingerprint?: string | null;
  managed_control_count?: number;
  managed_control_fingerprint?: string | null;
  live_preview_updated_at?: string | null;
  thread_session_count?: number;
  fingerprint: string;
}

export interface AgentSessionWorkspaceResponse {
  session: AgentSession;
  /** The server's transcript revision, sent also when the projection is skipped. */
  transcript_revision?: number | null;
  thread: AgentSessionThreadResponse;
  projection: AgentSessionProjectionResponse;
  workspace_revision: AgentSessionWorkspaceRevision;
  /** The provider has live managed control but does not expose transcript data yet. */
  control_only?: boolean;
}

export type AgentSessionStatus =
  | "working"
  | "thinking"
  | "idle"
  | "completed"
  | "active";

export type PresenceState = components["schemas"]["PresenceState"];

export interface SessionPreferencesUpdate {
  if_preference_version?: string;
  done?: boolean;
  done_through?: string;
  read_through?: string;
  hidden?: boolean;
  notification_muted?: boolean;
}

export interface SessionPreferencesResponse {
  preference_version?: string | null;
  session_id: string;
  done_at: string | null;
  last_read_at: string | null;
  hidden: boolean;
  notification_muted: boolean;
}
export type SessionRateLimit = components["schemas"]["SessionRateLimitResponse"];
export type SessionWorktree = components["schemas"]["SessionWorktreeResponse"];
export type SessionCron = components["schemas"]["SessionCronResponse"];

export interface TaskNotificationPayload {
  task_id?: string | null;
  tool_use_id?: string | null;
  status?: string | null;
  summary?: string | null;
  description?: string | null;
  agent_type?: string | null;
  duration_ms?: number | null;
  subagent_tokens?: number | null;
  total_tokens?: number | null;
  tool_uses?: number | null;
  result?: string | null;
  note?: string | null;
  source?: string | null;
  additional_items?: TaskNotificationPayload[] | null;
  [key: string]: unknown;
}

export interface ApiErrorPayload {
  error?: string | null;
  details?: string | null;
  message?: string | null;
  status_code?: number | null;
  attempt?: number | null;
  retry_attempt?: number | null;
  max_retries?: number | null;
  retry_in_ms?: number | null;
  will_retry?: boolean | null;
  provider?: string | null;
  /** Set when the provider gave up on the request (not a retry). */
  terminal?: boolean | null;
  /** For a request the provider gave up on: what kind of failure, and its headline ("Usage limit reached"). */
  failure_class?: string | null;
  headline?: string | null;
  /** What happened and what to do, in plain words; the provider's own words stay in `error`. */
  sentence?: string | null;
  /** For a reply cut off by the machine sleeping: when it went to sleep (the provider writes its error on wake). */
  cut_off_at?: string | null;
  [key: string]: unknown;
}

export interface AgentTurnUsage {
  /** Fresh input, excluding cache reads and cache writes. */
  input_tokens?: number | null;
  output_tokens?: number | null;
  cache_read_input_tokens?: number | null;
  cache_creation_input_tokens?: number | null;
  thinking_tokens?: number | null;
  /** Context size at the last model call of the turn. */
  context_tokens?: number | null;
  context_window?: number | null;
  model?: string | null;
  effort?: string | null;
  calls?: number | null;
  cost_usd?: number | null;
}

export interface AgentEventTurnEnd {
  duration_ms: number;
  ended_at: string;
  message_count?: number | null;
  /** Codex and Claude report how the turn ended. */
  outcome?: "completed" | "aborted" | "interrupted" | "error" | (string & {});
  stop_hook_summary?: string | null;
  /** Signal source that closed the turn (e.g. turn_duration, stop_hook_summary). */
  source?: string | null;
  /** Background agents still running when this turn ended, when reported. */
  pending_background_agents?: number | null;
  /** Background work the transcript shows still running when the turn ended. */
  pending_background?: AgentTurnPendingBackground | null;
  /** Summed step usage for this turn, when the provider reported any. */
  usage?: AgentTurnUsage | null;
}

/** Background work a turn end left running; `summary` is server-owned copy ("2 commands"). */
export interface AgentTurnPendingBackground {
  details?: string[] | null;
  count: number;
  kinds?: Record<string, number>;
  summary: string;
}

export interface AgentSessionLastTurn {
  duration_ms: number;
  ended_at: string;
  event_id?: string | null;
  outcome?: "completed" | "aborted" | "interrupted" | "error" | (string & {});
  stop_hook_summary?: string | null;
  pending_background_agents?: number | null;
  pending_background?: AgentTurnPendingBackground | null;
  usage?: AgentTurnUsage | null;
}

export interface AgentEventInputOrigin {
  authored_via: "longhouse" | "terminal";
  origin?: "user" | "wake" | null;
  session_input_id?: number | null;
  client_request_id?: string | null;
  /** Images still kept for this send, in upload order; `url` is owner-authenticated and expires 24 h after the send. */
  attachments?: AgentEventInputAttachment[] | null;
  /** How many images the send carried; can exceed `attachments` once the bytes expired. */
  attachment_count?: number | null;
  /** Deprecated: the URLs of `attachments`, kept for iOS builds that predate it. */
  attachment_urls?: string[] | null;
  /** The provider's answer to this slash command, from its receipt. */
  command?: InputCommandResponse | null;
}

export interface AgentEventInputAttachment {
  filename: string;
  mime_type: string;
  byte_size: number;
  url?: string | null;
}

export type AgentEventId = string | number;

export type ToolPresentationDisposition =
  | "exact"
  | "parsed"
  | "generic"
  | "unknown"
  | "invalid";
export type ToolPresentationTier = "noise" | "context" | "action";
export type ToolPresentationAggregate = "search" | "read" | "list" | "wait";

export interface AgentShellSummaryOperation {
  key: string;
  label: string;
  executable: string;
  subcommands: string[];
  count: number;
}

export interface AgentShellCommandSummary {
  version: number;
  confidence: "syntactic" | "partial" | "opaque";
  operations: AgentShellSummaryOperation[];
  candidate_count: number;
  truncated: boolean;
  dynamic: boolean;
  parse_error?: string | null;
  parser_id: string;
  shape_registry_version: number;
}

export interface AgentToolPresentationChild {
  version: number;
  child_id: string;
  disposition: ToolPresentationDisposition;
  tool_name: string;
  label: string;
  icon: string;
  color: string;
  tier: ToolPresentationTier;
  aggregate?: ToolPresentationAggregate | null;
  mcp_namespace?: string | null;
  tool_input_json?: unknown;
  rule_id: string;
  source_span?: number[];
  input_complete?: boolean;
  result_forwarded?: boolean;
}

export interface AgentToolPresentation {
  version: number;
  disposition: ToolPresentationDisposition;
  tool_name: string;
  source_tool_name: string;
  execution_method?: string | null;
  label: string;
  icon: string;
  color: string;
  tier: ToolPresentationTier;
  aggregate?: ToolPresentationAggregate | null;
  mcp_namespace?: string | null;
  tool_input_json?: unknown;
  rule_id: string;
  wrapper_recedes: boolean;
  children?: AgentToolPresentationChild[];
  shell_summary?: AgentShellCommandSummary | null;
}

/** A slash command on a user row, as the provider's transcript recorded it. */
export interface AgentEventItemCommand {
  name: string;
  description?: string | null;
  /** False when the provider passed a leading `/name` to the model as plain text (e.g. a typo in Antigravity). */
  recognized?: boolean;
}

/** Canonical item facts the host normalizer asserted for one row. */
export interface AgentEventItem {
  /** `tool_start`: a tool call the provider announced as it started; the complete call row with the same tool_call_id replaces it. */
  kind?: "reasoning" | "turn_end" | "tool_start" | "compaction" | null;
  phase?: "commentary" | "final" | null;
  phase_source?: "native" | "derived" | null;
  visibility?: "full" | "summary" | "withheld" | null;
  intent?: string | null;
  end_reason?: "completed" | "interrupted" | "aborted" | "error" | "length" | "hook_continued" | "unknown" | null;
  /** The time the provider stamped on the row when it is earlier than `timestamp`, which is when the row sorts (an Antigravity mid-turn steer). */
  provider_time?: string | null;
  /** On a user row: the slash command the provider recorded in its transcript. */
  command?: AgentEventItemCommand | null;
  /** On an assistant row: this reply ended the active goal. */
  goal_end?: "complete" | "cancelled" | null;
}

/**
 * One context compaction record as the provider wrote it. Rows that share
 * `key` are parts of one compaction; a marker's `covers` lists the other keys
 * its summary may carry. Every count is recorded unless named in `derived`.
 */
export interface AgentEventCompaction {
  key: string;
  part: "marker" | "summary" | "whole";
  kind?: "full" | "micro";
  trigger?: string | null;
  pre_tokens?: number | null;
  post_tokens?: number | null;
  summary_tokens?: number | null;
  tokens_saved?: number | null;
  duration_ms?: number | null;
  /** `text`: this row's content_text is the summary. `encrypted`: the provider stored it unreadable. */
  summary?: "text" | "encrypted" | null;
  derived?: string[];
  covers?: string[];
  legacy?: boolean;
}

export interface AgentEvent {
  id: AgentEventId;
  cursor?: string | null;
  role: string;
  content_text: string | null;
  /** Parser-owned semantic kind for provider-authored status rows. */
  interaction_kind?: string | null;
  /** Canonical item facts: phase, reasoning visibility, tool intent, turn end. */
  item?: AgentEventItem | null;
  raw_content_text?: string | null;
  input_origin?: AgentEventInputOrigin | null;
  /** Provider turn accounting stamped on the event the turn ended on. */
  turn_end?: AgentEventTurnEnd | null;
  tool_name?: string | null;
  /** Provider-native tool input; free-form tools may emit a JSON string. */
  tool_input_json: unknown;
  tool_output_text: string | null;
  tool_call_id: string | null;
  tool_presentation?: AgentToolPresentation | null;
  tool_call_state?: "running" | "completed" | "dropped" | "failed" | null;
  tool_intent?: string | null;
  /** authored: the agent wrote tool_intent as the purpose; derived: Longhouse built it from the arguments. */
  tool_intent_source?: "authored" | "derived" | null;
  /** The call's literal target (full command, path, pattern or URL); shown on hover. */
  tool_target?: string | null;
  /** The call returned because its work moved to the background: the provider's task id, as in `delegation.items`. */
  background_task_id?: string | null;
  message_phase?: "commentary" | "final_answer" | null;
  reasoning_withheld?: boolean;
  task_notification?: TaskNotificationPayload | null;
  waiting_background_agents?: number | null;
  api_error?: ApiErrorPayload | null;
  /** On a compaction_boundary row, what the provider reported; absent keys were not reported. */
  compaction?: AgentEventCompaction | null;
  /** This row says the session's machine was asleep from slept_at to woke_at. */
  machine_sleep?: { machine?: string | null; slept_at: string; woke_at: string } | null;
  timestamp: string;
  in_active_context?: boolean;
  branch_id?: number | null;
  is_head_branch?: boolean;
  media_refs?: AgentEventMediaRef[];
  /** `live_provisional` on a row built from the live preview, not a durable event. */
  event_origin?: string | null;
  /** Lite pages: the tool input was cut to what its collapsed row needs. */
  tool_input_truncated?: boolean;
  /** Lite pages: the output is the collapsed row's preview of a longer body. */
  tool_output_truncated?: boolean;
  tool_output_original_chars?: number | null;
  /** Lite pages: the full output (not sent) reads as a structured failure. */
  tool_output_failed?: boolean;
  /** Set by lite hydration on a cut event: where to fetch its full body. */
  lite_body?: { session_id: string; cursor: string };
}

/** Full tool bodies for events a lite page sent as previews. */
export interface SessionEventBody {
  id: string;
  cursor: string;
  content_text: string | null;
  tool_name: string | null;
  tool_input_json: unknown;
  tool_output_text: string | null;
  tool_presentation: AgentToolPresentation | null;
}

export interface SessionEventBodiesResponse {
  events: SessionEventBody[];
  missing: string[];
}

/** One user turn from the server's turn index (every turn, not just the loaded ones). */
export type SessionTurn = components["schemas"]["SessionTurn"];
export type SessionTurnIndexResponse = components["schemas"]["SessionTurnIndexResponse"];

export interface AgentSessionFilters {
  project?: string;
  provider?: string;
  environment?: string;
  device_id?: string;
  days_back?: number;
  query?: string;
  limit?: number;
  offset?: number;
  sort?: "relevance" | "recency";
  hide_autonomous?: boolean;
  include_hidden?: boolean;
}

/** One search lane that was requested and could not contribute. */
export interface SearchLaneFailure {
  lane: "lexical" | "dense" | "catalog";
  status_code: number;
  code: string;
  message: string;
  reason?: string | null;
}

export interface AgentFiltersResponse {
  projects: string[];
  providers: string[];
  machines: string[];
}

export interface TimelineSessionUpsertEvent {
  session: TimelineSessionCard;
  total?: number;
  has_real_sessions?: boolean;
  /** Server wall clock when the frame was written (ms epoch). */
  server_now_ms?: number;
}

export interface TimelineSessionRemoveEvent {
  thread_id: string;
  session_id?: string;
  total?: number;
  has_real_sessions?: boolean;
  server_now_ms?: number;
}

export interface TimelineSessionDelta {
  removed: Pick<TimelineSessionRemoveEvent, "thread_id" | "session_id">[];
  upserts: TimelineSessionCard[];
  total?: number;
  has_real_sessions?: boolean;
  server_now_ms?: number;
}

export interface TimelineSessionStreamConnected {
  stream_epoch?: string;
  runtime_epoch?: string;
  admission?: RuntimeAdmission;
  server_now_ms?: number;
}

export interface TimelineSessionStreamHandlers {
  onSnapshot?: (data: TimelineSessionsListResponse) => void;
  onConnected?: (data: TimelineSessionStreamConnected) => void;
  /** The stream opened again after a gap; frames in between may be missing. */
  onReconnected?: () => void;
  onHeartbeat?: (timestamp: string) => void;
  onHostLifecycle?: (data: HostLifecycle) => void;
  onDelta?: (event: TimelineSessionDelta) => void;
  onSessionUpsert?: (event: TimelineSessionUpsertEvent) => void;
  onSessionRemove?: (event: TimelineSessionRemoveEvent) => void;
  onError?: (error: Event) => void;
}

export interface TimelineSessionStreamOptions {
  skipInitialReplay?: boolean;
}

function dispatchTimelineStreamEvent(
  kind: string,
  payload: Record<string, unknown> = {},
) {
  if (typeof window === "undefined") {
    return;
  }
  window.dispatchEvent(
    new CustomEvent("longhouse:timeline-stream", {
      detail: { kind, ...payload },
    }),
  );
}

// ---------------------------------------------------------------------------
// API Functions
// ---------------------------------------------------------------------------

export function getTimelineSessionAnchor(
  session: Pick<
    AgentSession,
    "timeline_anchor_at" | "last_activity_at" | "started_at"
  >,
): string {
  return (
    session.timeline_anchor_at || session.last_activity_at || session.started_at
  );
}

export function getTimelineCardAnchor(
  card: Pick<TimelineSessionCard, "timeline_anchor_at" | "head">,
): string {
  return card.timeline_anchor_at || getTimelineSessionAnchor(card.head);
}

/**
 * List agent sessions with optional filters.
 */
export async function fetchAgentSessions(
  filters: AgentSessionFilters = {},
  signal?: AbortSignal,
): Promise<TimelineSessionsListResponse> {
  const params = new URLSearchParams();

  if (filters.project) params.set("project", filters.project);
  if (filters.provider) params.set("provider", filters.provider);
  if (filters.environment) params.set("environment", filters.environment);
  if (filters.device_id) params.set("device_id", filters.device_id);
  if (filters.days_back) params.set("days_back", String(filters.days_back));
  if (filters.query) params.set("query", filters.query);
  if (filters.limit) params.set("limit", String(filters.limit));
  if (filters.offset) params.set("offset", String(filters.offset));
  if (filters.sort) params.set("sort", filters.sort);
  if (filters.hide_autonomous === false) params.set("hide_autonomous", "false");
  if (filters.include_hidden) params.set("include_hidden", "true");

  const queryString = params.toString();
  const path = `${TIMELINE_SESSIONS_PREFIX}${queryString ? `?${queryString}` : ""}`;

  const groupedQueryMode = !!filters.query;
  if (groupedQueryMode) {
    const response = await request<TimelineSessionsListResponse>(path, {
      method: "GET",
      signal: withReadDeadline(signal, LIST_READ_DEADLINE_MS),
    });
    return {
      ...response,
      query_grouping_mode: "grouped_results",
      query_grouping_has_more:
        (filters.offset || 0) + response.sessions.length < response.total,
      query_grouping_source_count: response.sessions.length,
    };
  }

  return request<TimelineSessionsListResponse>(path, {
    method: "GET",
    signal: withReadDeadline(signal, LIST_READ_DEADLINE_MS),
  });
}

function buildTimelineSessionsParams(
  filters: AgentSessionFilters = {},
): URLSearchParams {
  const params = new URLSearchParams();

  if (filters.project) params.set("project", filters.project);
  if (filters.provider) params.set("provider", filters.provider);
  if (filters.environment) params.set("environment", filters.environment);
  if (filters.device_id) params.set("device_id", filters.device_id);
  if (filters.days_back) params.set("days_back", String(filters.days_back));
  if (filters.query) params.set("query", filters.query);
  if (filters.limit) params.set("limit", String(filters.limit));
  if (filters.offset) params.set("offset", String(filters.offset));
  if (filters.sort) params.set("sort", filters.sort);
  if (filters.hide_autonomous === false) params.set("hide_autonomous", "false");
  if (filters.include_hidden) params.set("include_hidden", "true");

  return params;
}

export function parseStreamEventData<T>(event: MessageEvent): T | null {
  try {
    return JSON.parse(event.data) as T;
  } catch {
    return null;
  }
}

/** Streams waiting out a retry delay, so evidence that the server is back can end the wait. */
const streamsWaitingToRetry = new Set<() => void>();

/**
 * The server just answered a read: connect every stream that is sitting out a
 * retry delay now, instead of after the rest of a backoff grown during an
 * outage. A stream that is connected is untouched.
 */
export function nudgeEventStreams(): void {
  for (const reconnectNow of Array.from(streamsWaitingToRetry)) reconnectNow();
}

export function connectEventStream(
  url: string,
  configure: (eventSource: EventSource) => void,
  options: { onReconnected?: () => void } = {},
): () => void {
  let eventSource: EventSource | null = null;
  let retryTimer: number | null = null;
  let retryDelay = 1_000;
  let disposed = false;
  let hasOpened = false;

  const reconnectNow = () => {
    if (retryTimer === null) return;
    window.clearTimeout(retryTimer);
    retryTimer = null;
    streamsWaitingToRetry.delete(reconnectNow);
    retryDelay = 1_000;
    connect();
  };

  const connect = () => {
    if (disposed) return;
    const source = new EventSource(url, { withCredentials: true });
    eventSource = source;
    configure(source);
    source.addEventListener("open", () => {
      retryDelay = 1_000;
      // Every open after the first follows a gap in which frames may have been
      // missed, whether the browser reconnected by itself or this code did, and
      // the server only replays within its buffer: the caller reads again.
      if (hasOpened) options.onReconnected?.();
      hasOpened = true;
    });
    source.addEventListener("error", () => {
      // EventSource retries network drops, but an HTTP error during a deploy
      // closes it permanently. Recreate only that terminal transport state.
      if (
        disposed ||
        source.readyState !== EventSource.CLOSED ||
        retryTimer !== null
      )
        return;
      source.close();
      streamsWaitingToRetry.add(reconnectNow);
      retryTimer = window.setTimeout(() => {
        retryTimer = null;
        streamsWaitingToRetry.delete(reconnectNow);
        connect();
      }, retryDelay);
      retryDelay = Math.min(retryDelay * 2, 30_000);
    });
  };

  connect();
  return () => {
    disposed = true;
    if (retryTimer !== null) window.clearTimeout(retryTimer);
    streamsWaitingToRetry.delete(reconnectNow);
    eventSource?.close();
  };
}

export function connectTimelineSessionsStream(
  filters: AgentSessionFilters = {},
  handlers: TimelineSessionStreamHandlers = {},
  options: TimelineSessionStreamOptions = {},
): () => void {
  const params = buildTimelineSessionsParams(filters);
  if (handlers.onSnapshot && handlers.onDelta) params.set("batch_changes", "true");
  if (handlers.onSnapshot) params.set("snapshot", "true");
  else if (options.skipInitialReplay) {
    params.set("skip_initial_replay", "true");
  }
  const workerId =
    typeof window !== "undefined" ? window.__TEST_WORKER_ID__ : undefined;
  if (workerId !== undefined) {
    params.set("worker", String(workerId));
  }
  const queryString = params.toString();
  const url = buildUrl(
    `${TIMELINE_SESSIONS_PREFIX}/stream${queryString ? `?${queryString}` : ""}`,
  );
  return connectEventStream(url, (eventSource) => {
    eventSource.addEventListener("connected", (event: MessageEvent) => {
      const data =
        parseStreamEventData<TimelineSessionStreamConnected>(event) ?? {};
      dispatchTimelineStreamEvent("connected", {
        stream_epoch: data.stream_epoch,
      });
      handlers.onConnected?.(data);
      observeHostLinkConnected({
        runtime_epoch: data.runtime_epoch,
        admission: data.admission,
      });
    });
    eventSource.addEventListener("host_lifecycle", (event: MessageEvent) => {
      const data = parseStreamEventData<HostLifecycle>(event);
      if (!data) return;
      observeHostLifecycle(data);
      handlers.onHostLifecycle?.(data);
    });

    eventSource.addEventListener("heartbeat", (event: MessageEvent) => {
      const data = parseStreamEventData<{ timestamp: string }>(event);
      dispatchTimelineStreamEvent("heartbeat", { timestamp: data?.timestamp });
      if (data?.timestamp) {
        handlers.onHeartbeat?.(data.timestamp);
      }
    });

    eventSource.addEventListener("timeline_snapshot", (event: MessageEvent) => {
      const data = parseStreamEventData<TimelineSessionsListResponse>(event);
      if (Array.isArray(data?.sessions)) handlers.onSnapshot?.(data);
      else handlers.onError?.(event);
    });

    eventSource.addEventListener("timeline_delta", (event: MessageEvent) => {
      const data = parseStreamEventData<TimelineSessionDelta>(event);
      // Reject the entire change if a row is malformed so the view can
      // recover without first applying a partial removal.
      if (
        !Array.isArray(data?.removed) ||
        !Array.isArray(data.upserts) ||
        !data.removed.every((row) => typeof row?.thread_id === "string" && row.thread_id.length > 0) ||
        !data.upserts.every((card) =>
          typeof card?.thread_id === "string" && card.thread_id.length > 0 &&
          typeof card.head?.id === "string" && card.head.id.length > 0 && card.head.session_state,
        )
      ) {
        handlers.onError?.(event);
        return;
      }
      dispatchTimelineStreamEvent("timeline_delta", {
        removed: data.removed.length,
        upserts: data.upserts.length,
      });
      handlers.onDelta?.(data);
    });

    eventSource.addEventListener("session_upsert", (event: MessageEvent) => {
      const data = parseStreamEventData<TimelineSessionUpsertEvent>(event);
      if (data?.session) {
        dispatchTimelineStreamEvent("session_upsert", {
          session_id: data.session.head?.id ?? data.session.thread_id,
        });
        handlers.onSessionUpsert?.(data);
      }
    });

    eventSource.addEventListener("session_remove", (event: MessageEvent) => {
      const data = parseStreamEventData<TimelineSessionRemoveEvent>(event);
      if (data?.thread_id) {
        dispatchTimelineStreamEvent("session_remove", {
          thread_id: data.thread_id,
        });
        handlers.onSessionRemove?.(data);
      }
    });

    eventSource.onerror = (error) => {
      handlers.onError?.(error);
    };
  }, { onReconnected: handlers.onReconnected });
}

// ---------------------------------------------------------------------------
// Session workspace SSE stream
// ---------------------------------------------------------------------------

export interface SessionWorkspaceStreamConnected {
  session_id: string;
  stream_epoch?: string;
  /** Where the transcript is as this stream opens. */
  transcript_revision?: number | null;
  /**
   * The fingerprint of the receipts input rows are drawn from as this stream
   * opens (with `inputs=rows`), as reads stamp it: a page holding another
   * fingerprint missed a change no frame will carry.
   */
  inputs_sig?: string;
  server_now_ms?: number;
  runtime_epoch?: string;
  admission?: RuntimeAdmission;
}

export interface SessionWorkspaceStreamReplayGap {
  session_id: string;
  requested_seq: number;
  earliest_seq: number | null;
  latest_seq: number;
  reason: string;
  stream_epoch?: string;
}

export interface SessionWorkspaceStreamChange {
  session_id: string;
  change_kind?: string | null;
  latest_event_id: number;
  thread_session_count: number;
  detect_ms?: number;
  latest_event_emitted_at_ms?: number | null;
  server_fanout_at_ms?: number | null;
  server_now_ms?: number;
  catalog_commit_seq?: number | null;
  pubsub_seq?: number;
  transcript_preview?: SessionTranscriptPreview | null;
  /** "follows": a `projection_delta` frame with the newest rows is on its way. */
  projection_delta?: "follows" | null;
  /** "follows": a `state_delta` frame with updated session state is on its way. */
  state_delta?: "follows" | null;
  /**
   * "unchanged" (a console_turn or runtime frame with no `projection_delta`):
   * the server checked the session's inputs and no input row changed.
   */
  input_rows?: "unchanged" | null;
  /**
   * The burst held a receipt, turn or runtime change, which can move an
   * input row whatever kind the frame names (a turn ending beside an ingest
   * is named "ingest"). Absent for an ingest alone, and from older servers.
   */
  inputs_moved?: boolean;
  /** Where the transcript is after this wake; absent on preview frames. */
  transcript_revision?: number | null;
  /** Replayed from the server's buffer on reconnect: its fanout stamp is how long this tab was away. */
  replayed?: boolean;
  /** Ingest timing of a live envelope (ms): provider to seen, engine, upload, server. Echoed back on paint. */
  trace?: Record<string, number | null>;
  /** The rows this ingest's commit added (opt-in `wakeRows`), already hydrated. */
  rows?: SessionWakeRows | null;
  /** Why an ingest wake carries no rows (opt-in `wakeRows`). */
  rows_skipped?: string | null;
}

/**
 * The rows one ingest commit appended, as a read at `transcript_revision`
 * returns them. The Rust Runtime Host accepts `wake_rows` but does not send
 * rows on the wake yet, so this is always absent today. They continue the
 * transcript at `base_revision`; `tool_states` are the new states of calls
 * held before them that this commit finished.
 */
export interface SessionWakeRows extends AgentSessionProjectionResponse {
  base_revision: number;
  transcript_revision: number;
  tool_states: Record<string, string>;
  events_added: number;
}

/** The newest head rows, pushed after an ingest wake (opt-in). */
export interface SessionWorkspaceProjectionDelta {
  session_id: string;
  pubsub_seq?: number;
  server_now_ms?: number;
  /** The burst held a receipt, turn or runtime change. Missing counts as true. */
  inputs_moved?: boolean;
  /** A delta after `anchor_cursor`, the shape a cursor read with anchor=start returns. */
  delta: AgentSessionProjectionResponse & { anchor_cursor: string };
}

/** Updated session header/state pushed inline after a workspace wake (opt-in). */
export interface SessionWorkspaceStateDelta {
  session_id: string;
  pubsub_seq?: number;
  server_now_ms?: number;
  state: {
    session: AgentSession;
    transcript_revision?: number | null;
    workspace_revision?: AgentSessionWorkspaceResponse["workspace_revision"];
  };
}

export interface SessionWorkspaceStreamHandlers {
  onConnected?: (data: SessionWorkspaceStreamConnected) => void;
  onReplayGap?: (data: SessionWorkspaceStreamReplayGap) => void;
  onWorkspaceChanged?: (data: SessionWorkspaceStreamChange) => void;
  onProjectionDelta?: (data: SessionWorkspaceProjectionDelta) => void;
  onStateDelta?: (data: SessionWorkspaceStateDelta) => void;
  onHeartbeat?: (timestamp: string) => void;
  onError?: (error: Event) => void;
  onHostLifecycle?: (data: HostLifecycle) => void;
}

/**
 * Connect to a per-session SSE stream that fires on any workspace-visible
 * mutation (ingest, presence, runtime, session actions).  Returns a cleanup
 * function that closes the EventSource.
 */
export function connectSessionWorkspaceStream(
  sessionId: string,
  handlers: SessionWorkspaceStreamHandlers = {},
  options: {
    skipInitial?: boolean;
    knownWorkspaceFingerprint?: string | null;
    streamEpoch?: string | null;
    /** Live item kinds this client can draw beyond reply, tool and subagent. */
    previewKinds?: readonly string[];
    /** Ask for the newest rows after each ingest wake instead of reading them back. */
    projectionDelta?: boolean;
    /** Ask for updated session header/state inline instead of refetching /workspace. */
    includeState?: boolean;
    /** Ask for the rows an ingest commit added on the wake itself. */
    wakeRows?: boolean;
  } = {},
): () => void {
  const params = new URLSearchParams();
  if (options.projectionDelta) {
    params.set("projection_delta", "true");
    // Deltas carry input rows, and come on a receipt or turn change too.
    params.set("inputs", "rows");
  }
  if (options.wakeRows) {
    params.set("wake_rows", "true");
  }
  if (options.includeState) {
    params.set("include_state", "true");
  }
  if (options.previewKinds?.length) {
    params.set("preview_kinds", options.previewKinds.join(","));
  }
  if (options.skipInitial) {
    params.set("skip_initial", "true");
  }
  if (options.knownWorkspaceFingerprint) {
    params.set(
      "known_workspace_fingerprint",
      options.knownWorkspaceFingerprint,
    );
  }
  if (options.streamEpoch) {
    params.set("stream_epoch", options.streamEpoch);
  }
  const queryString = params.toString();
  const url = buildUrl(
    `${TIMELINE_SESSIONS_PREFIX}/${sessionId}/workspace/stream${queryString ? `?${queryString}` : ""}`,
  );
  return connectEventStream(url, (eventSource) => {
    eventSource.addEventListener("connected", (event: MessageEvent) => {
      const data = parseStreamEventData<SessionWorkspaceStreamConnected>(event);
      dispatchTimelineStreamEvent("workspace_connected", {
        session_id: data?.session_id ?? sessionId,
        server_now_ms: data?.server_now_ms,
        client_received_at_ms: Date.now(),
      });
      handlers.onConnected?.(data ?? { session_id: sessionId });
      if (data) {
        observeHostLinkConnected({
          runtime_epoch: data.runtime_epoch,
          admission: data.admission,
        });
      }
    });

    eventSource.addEventListener("workspace_changed", (event: MessageEvent) => {
      const data = parseStreamEventData<SessionWorkspaceStreamChange>(event);
      if (data?.rows) {
        data.rows = hydrateLiteProjection(data.rows) as SessionWakeRows;
      }
      if (data) {
        dispatchTimelineStreamEvent("workspace_changed", {
          session_id: data.session_id,
          change_kind: data.change_kind ?? null,
          latest_event_id: data.latest_event_id,
          latest_event_emitted_at_ms: data.latest_event_emitted_at_ms ?? null,
          server_fanout_at_ms: data.server_fanout_at_ms ?? null,
          server_now_ms: data.server_now_ms,
          catalog_commit_seq: data.catalog_commit_seq ?? null,
          pubsub_seq: data.pubsub_seq,
          client_received_at_ms: Date.now(),
          has_transcript_preview: Object.prototype.hasOwnProperty.call(
            data,
            "transcript_preview",
          ),
          transcript_preview_event_id:
            data.transcript_preview?.event_id ?? null,
          transcript_preview_origin:
            data.transcript_preview?.event_origin ?? null,
          transcript_preview_text_length:
            data.transcript_preview?.text?.length ?? null,
        });
        handlers.onWorkspaceChanged?.(data);
      }
    });
    eventSource.addEventListener("projection_delta", (event: MessageEvent) => {
      const data = parseStreamEventData<SessionWorkspaceProjectionDelta>(event);
      if (data?.delta?.anchor_cursor) {
        handlers.onProjectionDelta?.({
          ...data,
          delta: { ...hydrateLiteProjection(data.delta), anchor_cursor: data.delta.anchor_cursor },
        });
      }
    });
    eventSource.addEventListener("state_delta", (event: MessageEvent) => {
      const data = parseStreamEventData<SessionWorkspaceStateDelta>(event);
      if (data?.state?.session) {
        handlers.onStateDelta?.(data);
      }
    });
    eventSource.addEventListener("host_lifecycle", (event: MessageEvent) => {
      const data = parseStreamEventData<HostLifecycle>(event);
      if (!data) return;
      observeHostLifecycle(data);
      handlers.onHostLifecycle?.(data);
    });

    eventSource.addEventListener("replay_gap", (event: MessageEvent) => {
      const data = parseStreamEventData<SessionWorkspaceStreamReplayGap>(event);
      if (data) {
        handlers.onReplayGap?.(data);
      }
    });

    eventSource.addEventListener("heartbeat", (event: MessageEvent) => {
      const data = parseStreamEventData<{ timestamp: string }>(event);
      if (data?.timestamp) {
        handlers.onHeartbeat?.(data.timestamp);
      }
    });

    eventSource.onerror = (error) => {
      handlers.onError?.(error);
    };
  });
}

/** Re-check ended Helm Resume eligibility and return its terminal handoff. */
export async function createSessionResumeIntent(
  sessionId: string,
): Promise<SessionResumeIntent> {
  return request<SessionResumeIntent>(
    `${TIMELINE_SESSIONS_PREFIX}/${sessionId}/resume-intent`,
    { method: "POST" },
  );
}

/** One worker transcript a tool call spawned. */
export interface SessionSubagent {
  metadata?: {
    origin_kind?: string | null;
    finished_at?: string | null;
    live_observed_at?: string | null;
    live_valid_until?: string | null;
    live_step_label?: string | null;
    live_current_tool?: string | null;
  };
  session_id: string;
  provider: string;
  provider_session_id?: string | null;
  parent_session_id?: string | null;
  parent_tool_call_id: string | null;
  parent_agent_id?: string | null;
  run_id: string | null;
  agent_type?: string | null;
  description?: string | null;
  model?: string | null;
  is_fork?: boolean | null;
  spawn_depth?: number | null;
  finished?: boolean | null;
  live_status?: string | null;
  duration_ms?: number | null;
  input_tokens?: number | null;
  output_tokens?: number | null;
  total_tokens?: number | null;
  context_tokens?: number | null;
  context_window?: number | null;
  started_at: string | null;
  last_activity_at: string | null;
  ended_at: string | null;
  user_messages: number;
  assistant_messages: number;
  tool_calls: number;
  title: string | null;
  first_user_message_preview: string | null;
  last_visible_text_preview: string | null;
}

export interface SubagentReference {
  kind: string;
  session_id: string | null;
  provider_session_id: string;
  parent_tool_call_id?: string | null;
  at?: string | null;
  metadata?: Record<string, unknown>;
}

export interface SessionSubagentsResponse {
  child_references?: SubagentReference[];
  session_id: string;
  children: SessionSubagent[];
}

/**
 * Workers this session spawned. They are hidden from the timeline by design —
 * a subagent is a turn artifact, not a session — so this is the route that
 * makes them reachable from the work they belong to.
 */
export async function fetchSessionSubagents(
  sessionId: string,
  signal?: AbortSignal,
): Promise<SessionSubagentsResponse> {
  return request<SessionSubagentsResponse>(
    `${TIMELINE_SESSIONS_PREFIX}/${sessionId}/subagents?limit=500`,
    { method: "GET", signal: withReadDeadline(signal) },
  );
}

/**
 * A session read that has not answered by now never will. Hosted 200-row
 * tail reads took 0.8-3.6 s on 2026-11-15 and a live read is bounded by a few
 * 4.25 s catalog calls, so 20 s is only reached by a dead request. Without it
 * one hung read kept the transcript lane busy for good while the header lane
 * kept updating. A false abort costs one backoff retry, not a frozen page.
 * A shorter per-round abort (near 6 s) was rejected: it would cut live reads
 * measured at up to 3.6 s under load.
 */
export const PROJECTION_READ_DEADLINE_MS = 20_000;

/**
 * The same bound for the session list: a hung list read would otherwise sit
 * "loading" forever, where a timeout becomes a retry.
 */
export const LIST_READ_DEADLINE_MS = 20_000;

function withReadDeadline(signal: AbortSignal | undefined, deadlineMs: number = PROJECTION_READ_DEADLINE_MS): AbortSignal {
  const deadline = AbortSignal.timeout(deadlineMs);
  return signal ? AbortSignal.any([signal, deadline]) : deadline;
}

export async function fetchAgentSessionProjection(
  sessionId: string,
  options: {
    limit?: number;
    offset?: number;
    anchor?: "start" | "tail";
    branch_mode?: "head" | "all";
    /** With anchor "tail": older than this event. With anchor "start": newer (a delta). */
    cursor?: string | null;
    signal?: AbortSignal;
  } = {},
): Promise<AgentSessionProjectionResponse> {
  const params = new URLSearchParams();
  params.set("detail", "lite");
  // Longhouse's own inputs come back as rows among the transcript's.
  params.set("inputs", "rows");

  if (options.limit) params.set("limit", String(options.limit));
  if (options.offset) params.set("offset", String(options.offset));
  if (options.anchor && options.anchor !== "start")
    params.set("anchor", options.anchor);
  if (options.branch_mode) params.set("branch_mode", options.branch_mode);
  if (options.cursor) params.set("cursor", options.cursor);

  const queryString = params.toString();
  const path = `${TIMELINE_SESSIONS_PREFIX}/${sessionId}/projection${queryString ? `?${queryString}` : ""}`;

  return hydrateLiteProjection(
    await request<AgentSessionProjectionResponse>(path, {
      method: "GET",
      cache: "no-store",
      signal: withReadDeadline(options.signal),
    }),
  );
}

export async function fetchAgentSessionWorkspace(
  sessionId: string,
  options: {
    limit?: number;
    branch_mode?: "head" | "all";
    /** false: header, HUD and transcript_revision only; the projection comes back empty. */
    include_projection?: boolean;
    signal?: AbortSignal;
  } = {},
): Promise<AgentSessionWorkspaceResponse> {
  const params = new URLSearchParams();
  params.set("detail", "lite");
  params.set("inputs", "rows");
  if (options.include_projection === false) params.set("include_projection", "false");

  if (options.limit) params.set("limit", String(options.limit));
  if (options.branch_mode) params.set("branch_mode", options.branch_mode);

  const queryString = params.toString();
  const path = `${TIMELINE_SESSIONS_PREFIX}/${sessionId}/workspace${queryString ? `?${queryString}` : ""}`;

  // The header lane has the same one-round-at-a-time shape as the
  // transcript's, so a hung read would freeze it the same way.
  return hydrateLiteWorkspace(
    await request<AgentSessionWorkspaceResponse>(path, {
      method: "GET",
      cache: "no-store",
      signal: withReadDeadline(options.signal),
    }),
  );
}

/** Full tool bodies for events a lite page sent as previews, by their cursors. */
export async function fetchSessionEventBodies(
  sessionId: string,
  cursors: string[],
): Promise<SessionEventBodiesResponse> {
  const params = new URLSearchParams();
  for (const cursor of cursors) params.append("cursor", cursor);
  return request<SessionEventBodiesResponse>(
    `${TIMELINE_SESSIONS_PREFIX}/${sessionId}/event-bodies?${params.toString()}`,
    { method: "GET" },
  );
}

/** Every user turn of a session, oldest first, without loading its transcript. */
export async function fetchSessionTurnIndex(
  sessionId: string,
  options: { branch_mode?: "head" | "all"; limit?: number } = {},
): Promise<SessionTurnIndexResponse> {
  const params = new URLSearchParams();
  if (options.branch_mode) params.set("branch_mode", options.branch_mode);
  if (options.limit) params.set("limit", String(options.limit));
  const queryString = params.toString();
  return request<SessionTurnIndexResponse>(
    `${TIMELINE_SESSIONS_PREFIX}/${sessionId}/turn-index${queryString ? `?${queryString}` : ""}`,
    { method: "GET", cache: "no-store" },
  );
}

export async function respondToPauseRequest(
  sessionId: string,
  pauseRequestId: string,
  body: PauseRequestResponseRequest,
): Promise<PauseRequestResponseResponse> {
  return request<PauseRequestResponseResponse>(
    `/sessions/${sessionId}/pause-requests/${pauseRequestId}/response`,
    {
      method: "POST",
      body: JSON.stringify(body),
    },
  );
}

/**
 * Get distinct filter values for dropdowns.
 */
export async function fetchAgentFilters(
  daysBack: number | null = null,
  includeHidden: boolean = false,
): Promise<AgentFiltersResponse> {
  const query = new URLSearchParams();
  // No range: the server uses the listing's own default window, which
  // covers a whole demo corpus.
  if (daysBack !== null) query.set("days_back", String(daysBack));
  if (includeHidden) query.set("include_hidden", "true");
  return request<AgentFiltersResponse>(
    `${TIMELINE_API_PREFIX}/filters?${query.toString()}`,
    {
      method: "GET",
    },
  );
}

// ---------------------------------------------------------------------------
// Recall Types
// ---------------------------------------------------------------------------

export type RecallSearchResult = components["schemas"]["RecallSearchResult"];
export type RecallExpandedTurn = components["schemas"]["RecallExpandedTurn"];
export type RecallResponse = components["schemas"]["RecallResponse"];
export type RecallContextResponse =
  components["schemas"]["RecallContextResponse"];

export interface RecallFilters {
  query: string;
  project?: string;
  provider?: string;
  mode?: "auto" | "lexical" | "semantic";
  since_days?: number;
  max_results?: number;
}

// ---------------------------------------------------------------------------
// Recall API Functions
// ---------------------------------------------------------------------------

/**
 * Recall: compact turn-level search cards.
 */
export async function fetchRecall(
  filters: RecallFilters,
): Promise<RecallResponse> {
  const params = new URLSearchParams();
  params.set("query", filters.query);
  if (filters.project) params.set("project", filters.project);
  if (filters.provider) params.set("provider", filters.provider);
  if (filters.mode) params.set("mode", filters.mode);
  if (filters.since_days) params.set("since_days", String(filters.since_days));
  if (filters.max_results)
    params.set("max_results", String(filters.max_results));
  return request<RecallResponse>(
    `${TIMELINE_API_PREFIX}/recall?${params.toString()}`,
    { method: "GET" },
  );
}

/** Open one recall result under the server's fixed total content budget. */
export async function fetchRecallContext(
  ref: string,
  options: { before?: number; after?: number; max_content_bytes?: number } = {},
): Promise<RecallContextResponse> {
  const params = new URLSearchParams({ ref });
  if (options.before !== undefined)
    params.set("before", String(options.before));
  if (options.after !== undefined) params.set("after", String(options.after));
  if (options.max_content_bytes !== undefined)
    params.set("max_content_bytes", String(options.max_content_bytes));
  return request<RecallContextResponse>(
    `${TIMELINE_API_PREFIX}/recall/context?${params.toString()}`,
    { method: "GET" },
  );
}

// ---------------------------------------------------------------------------
// Session preferences (done, read, hidden, notifications)
// ---------------------------------------------------------------------------

export async function updateSessionPreferences(
  sessionId: string,
  body: SessionPreferencesUpdate,
): Promise<SessionPreferencesResponse> {
  return request(`${TIMELINE_SESSIONS_PREFIX}/${sessionId}/preferences`, {
    method: "PATCH",
    body: JSON.stringify(body),
  });
}

export async function setSessionDone(
  sessionId: string,
  done: boolean,
  doneThrough?: string | null,
  version?: string | null,
): Promise<Pick<SessionPreferencesResponse, "session_id" | "done_at" | "preference_version">> {
  const payload: SessionPreferencesUpdate = { done };
  if (done && doneThrough) {
    payload.done_through = doneThrough;
  }
  if (!version) return updateSessionPreferences(sessionId, payload);
  payload.if_preference_version = version;

  // A missing reply leaves the commit uncertain. Wait on a safe read, then
  // retry once only if the writer can still match the original session.
  for (let attempt = 0; ; attempt++) {
    try {
      return await updateSessionPreferences(sessionId, payload);
    } catch (error) {
      const uncertain = error instanceof TypeError ||
        (error instanceof ApiError && [502, 503, 504].includes(error.status));
      if (!uncertain && !(error instanceof ApiError && error.status === 412)) throw error;
      const { session } = await fetchAgentSessionWorkspace(sessionId, { include_projection: false });
      const state = session.session_state;
      if (session.id !== sessionId) throw error;
      if (done ? state.working_set === "history" && state.done_at : state.working_set === "open" && !state.done_at) {
        return {
          session_id: sessionId,
          done_at: state.done_at ?? null,
          preference_version: session.preference_version,
        };
      }
      if (!uncertain || attempt || session.preference_version !== version) throw error;
    }
  }
}

export async function markSessionRead(
  sessionId: string,
  readThrough: string,
): Promise<SessionPreferencesResponse> {
  return updateSessionPreferences(sessionId, { read_through: readThrough });
}

export async function setSessionTimelineVisibility(
  sessionId: string,
  hidden: boolean,
): Promise<SessionPreferencesResponse> {
  return updateSessionPreferences(sessionId, { hidden });
}

export interface SessionBranchRequest {
  message: string;
  client_request_id: string;
  display_name?: string | null;
  launch_surface?: string;
}

export interface SessionBranchResponse {
  session_id: string;
  thread_id: string;
  turn_id: string;
  run_id: string | null;
  state: string;
  created: boolean;
}

/** Branch an ended session into a new one that continues its conversation. */
export async function createSessionBranch(
  sessionId: string,
  body: SessionBranchRequest,
): Promise<SessionBranchResponse> {
  return request<SessionBranchResponse>(`/sessions/${sessionId}/branches`, {
    method: "POST",
    body: JSON.stringify({ launch_surface: "web", ...body }),
  });
}

export interface SessionContinuationTarget {
  device_id: string;
  machine_name: string;
  online: boolean;
  is_origin: boolean;
  mechanism: "in_place" | "native_fork" | "handoff_brief";
  default_cwd: string;
  workspaces: string[];
  provider_available: boolean;
  other_providers?: string[];
  unavailable_reason?: string | null;
}

export interface SessionContinuationTargetsResponse {
  provider: string;
  origin_device_id?: string | null;
  origin_machine_name?: string | null;
  targets: SessionContinuationTarget[];
}

export function previewAgentHandoff(sessionId: string) {
  return request<{ text: string; digest: string; estimated_tokens: number }>(
    `/sessions/${sessionId}/continuation-brief`,
  );
}

export interface SessionContinuationCreateRequest {
  target_provider?: string;
  handoff_digest?: string;
  allow_handoff_brief?: boolean;
  target_device_id: string;
  target_cwd?: string | null;
  message: string;
  client_request_id: string;
  model?: string | null;
  effort?: string | null;
  display_name?: string | null;
  launch_surface?: string;
}

export interface SessionContinuationCreateResponse {
  session_id: string;
  thread_id: string;
  turn_id: string;
  run_id: string | null;
  state: string;
  created: boolean;
  mechanism: "native_fork" | "handoff_brief";
  target_device_id: string;
  target_machine_name: string;
  target_cwd: string;
}

/** List enrolled machines that can run or continue this session. */
export async function fetchSessionContinuationTargets(
  sessionId: string,
): Promise<SessionContinuationTargetsResponse> {
  return request<SessionContinuationTargetsResponse>(
    `/sessions/${sessionId}/continuation-targets`,
  );
}

/** Continue a session on another online machine as a linked child Console session. */
export async function createSessionContinuation(
  sessionId: string,
  body: SessionContinuationCreateRequest,
): Promise<SessionContinuationCreateResponse> {
  return request<SessionContinuationCreateResponse>(
    `/sessions/${sessionId}/continuations`,
    {
      method: "POST",
      body: JSON.stringify({ launch_surface: "web", ...body }),
    },
  );
}
