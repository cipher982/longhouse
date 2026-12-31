import type { AgentEvent, AgentEventId, AgentSession, AgentSessionProjectionItem } from "@/shared/api/agents";
import { parseUTC } from "@/shared/lib/dateUtils";
import type {
  ActivityGroup,
  TimelineAction,
  TimelineItem,
  TimelineModel,
  TimelineSeam,
  TimelineSelection,
  ToolInteraction,
  SubagentChild,
} from "./types";
import { formatTime } from "./formatters";
import { formatEditStat, getEditStat } from "./editSummary";
import {
  colorTokenToCss,
  resolveToolInfo,
  toolAggregate,
  toolTier,
  isFinalAnswerTool,
  type ResolvedToolInfo,
  type ToolAggregate,
  type ToolColorToken,
  type ToolTier,
} from "./toolTiers.generated";
import { isReasoningEvent, stripLegacyReasoningPrefix } from "./thoughtProse";
import { compactionAliases, compactionKey } from "./compaction";
import { classifyShellCommand, isShellTool, type ShellSalience } from "./shellSalience";
import { formatFinalAnswer } from "./finalAnswer";
import { childrenForToolCall } from "./subagents";
import { isAntigravityAllTasksStopped } from "./providerNotice";

/** Latest completed activity calls shown when a run is expanded; the rest sit behind "Show N earlier", nothing is permanently hidden. */
export const EXPLORATION_OVERFLOW_VISIBLE = 8;

/**
 * Pi/OMP store one user message as several content blocks, and the engine used
 * to emit each block as its own user event — so a pasted screenshot rendered
 * the same prompt as two `you` rows. A fragment keeps the parent's native id
 * with a `-image-<n>` / `-text-<n>` suffix. Merging it back is what the
 * terminal showed: one prompt, one row.
 */
const USER_MESSAGE_FRAGMENT = /^(?:image|text)-\d+$/;

/**
 * Rows written before the engine stopped quoting the provider pointer still
 * carry it. It is not resolvable by any client, so the presentation drops the
 * suffix and keeps the readable marker.
 */
const LEGACY_MEDIA_POINTER = /; unsupported media reference: blob:sha256:[0-9a-f]{64}/g;

function isUserMessageFragment(baseId: AgentEventId, fragmentId: AgentEventId): boolean {
  const prefix = `${baseId}-`;
  const fragment = String(fragmentId);
  return fragment.startsWith(prefix) && USER_MESSAGE_FRAGMENT.test(fragment.slice(prefix.length));
}

function joinMessageParts(previous: string | null | undefined, next: string | null | undefined): string {
  const left = (previous ?? "").replace(LEGACY_MEDIA_POINTER, "").trim();
  const right = (next ?? "").replace(LEGACY_MEDIA_POINTER, "").trim();
  if (!left) return right;
  if (!right) return left;
  return `${left}\n\n${right}`;
}

type ActivityCategory = "search" | "read" | "list" | "view" | "edit" | "agent" | "call" | "run" | "wait";

// Counts are calls, zeros are omitted, and the verbs are a closed set that
// names an observable operation, never inferred intent (no "Planned" or
// "Understood"). Group labels are derived at read time; nothing is persisted.
const ACTIVITY_SUMMARY_ORDER: ActivityCategory[] = ["search", "read", "list", "view", "edit", "agent", "call", "run", "wait"];
const ACTIVITY_SUMMARY_LABEL: Record<ActivityCategory, string> = {
  search: "Searched",
  read: "Read",
  list: "Listed",
  view: "Viewed",
  edit: "Edited",
  agent: "Started",
  call: "Made",
  run: "Ran",
  wait: "Waited",
};
// The count moves into the label itself ("Read 2 files") instead of a
// separate pill, so the noun this category counts has to live somewhere too.
const ACTIVITY_SUMMARY_NOUN: Record<ActivityCategory, [string, string]> = {
  search: ["time", "times"],
  read: ["file", "files"],
  list: ["directory", "directories"],
  view: ["page", "pages"],
  edit: ["file", "files"],
  agent: ["agent", "agents"],
  call: ["call", "calls"],
  run: ["command", "commands"],
  wait: ["time", "times"],
};

function pluralizeNoun(category: ActivityCategory, count: number): string {
  const [singular, plural] = ACTIVITY_SUMMARY_NOUN[category];
  return count === 1 ? singular : plural;
}

function lowerFirst(text: string): string {
  return text.length > 0 ? text[0].toLowerCase() + text.slice(1) : text;
}

/** "a, b and c" — the join for a group's collapsed run label. No Oxford
 * comma before "and": the label reads as a sentence fragment, not a list. */
function joinWithAnd(parts: string[]): string {
  if (parts.length <= 1) return parts.join("");
  if (parts.length === 2) return `${parts[0]} and ${parts[1]}`;
  return `${parts.slice(0, -1).join(", ")} and ${parts[parts.length - 1]}`;
}

export function isOutsideActiveContext(event: AgentEvent | null | undefined): boolean {
  return event?.in_active_context === false;
}

export function isAgentToolInteraction(interaction: ToolInteraction): boolean {
  return interaction.toolName.toLowerCase() === "agent";
}

function interactionInput(interaction: ToolInteraction): unknown {
  return interaction.presentation?.tool_input_json ?? interaction.callEvent?.tool_input_json;
}

function interactionAggregate(interaction: ToolInteraction): ToolAggregate | null {
  return interaction.presentation?.aggregate ?? toolAggregate(interaction.toolName);
}

/**
 * Content-aware demotion for shell tools (Change B). A completed, successful
 * shell call whose command classifies as read-only demotes to noise and may
 * join exploration runs. Pending/running/orphan/dropped/failed calls and nonzero
 * exits never demote — errors and in-flight work must stay full-size.
 * Cached per interaction: this is consulted from render paths.
 */
const shellSalienceCache = new WeakMap<ToolInteraction, ShellSalience | null>();
export function getShellSalience(interaction: ToolInteraction): ShellSalience | null {
  const presentedToolName = interaction.presentation?.tool_name ?? interaction.toolName;
  if (!isShellTool(presentedToolName)) return null;
  const cached = shellSalienceCache.get(interaction);
  if (cached !== undefined) return cached;
  let result: ShellSalience | null = null;
  if (
    interaction.resultEvent &&
    interaction.pairing !== "orphan" &&
    interaction.pairing !== "pending" &&
    !isToolInteractionDropped(interaction) &&
    !isToolInteractionRunning(interaction) &&
    interaction.callEvent?.tool_call_state !== "failed"
  ) {
    const exitCode = getToolExitCode(interaction);
    // A lite page cuts long commands; a mutating tail past the cut must not
    // let the head demote the call, so a cut command never demotes.
    if ((exitCode == null || exitCode === 0) && !interaction.callEvent?.tool_input_truncated) {
      const projectedInput = interactionInput(interaction);
      const input = projectedInput
        ? getToolInputRecord(projectedInput)
        : null;
      // Antigravity run_command carries `CommandLine`.
      const command = input ? (input.command ?? input.cmd ?? input.CommandLine) : null;
      result = classifyShellCommand(command);
    }
  }
  shellSalienceCache.set(interaction, result);
  return result;
}

export function getToolTier(interaction: ToolInteraction): ToolTier {
  return getShellSalience(interaction)?.tier ?? interaction.presentation?.tier ?? toolTier(interaction.toolName);
}

const HUMAN_INTERACTION_TOOLS = new Set([
  "askuserquestion",
  "request_user_input",
  "request_permissions",
  "request_permission",
  "request_approval",
  "approval_request",
]);

const CHECKLIST_WRITE_TOOLS = new Set([
  "update_steps",
  "todowrite",
  "update_plan",
  "todo",
  "taskcreate",
  "taskupdate",
]);

/** A call that writes the agent's plan (Antigravity `update_steps`, Claude `TodoWrite`, Codex `update_plan`, ...). */
export function isChecklistWriteInteraction(interaction: ToolInteraction): boolean {
  const hasMcpNamespace = Boolean(interaction.presentation?.mcp_namespace) || interaction.toolName.startsWith("mcp__");
  return (
    !hasMcpNamespace &&
    [interaction.toolName, interaction.presentation?.tool_name]
      .filter(Boolean)
      .some((name) => CHECKLIST_WRITE_TOOLS.has(String(name).toLowerCase()))
  );
}

function normalizedInteractionIdentity(interaction: ToolInteraction): string {
  const presentation = interaction.presentation;
  return [interaction.toolName, presentation?.tool_name, presentation?.label]
    .filter(Boolean)
    .join(" ")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, " ")
    .trim();
}

function hasStructuredFailure(output: string | null | undefined): boolean {
  const text = (output || "").trim();
  if (!text) return false;
  if (/^\[tool error\]/i.test(text)) return true;
  try {
    const parsed = JSON.parse(text) as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return false;
    const record = parsed as Record<string, unknown>;
    const structuredExit = record.exit_code ?? record.exitCode;
    return record.ok === false || record.success === false || record.is_error === true
      || (typeof structuredExit === "number" && structuredExit !== 0);
  } catch {
    return false;
  }
}

export function isToolInteractionFailed(interaction: ToolInteraction): boolean {
  const state = String(interaction.callEvent?.tool_call_state || "").toLowerCase();
  if (state === "failed" || state === "error") return true;
  const exitCode = getToolExitCode(interaction);
  if (exitCode != null && exitCode !== 0) return true;
  // A lite page cuts a long output to its preview; the server judged the whole.
  if (interaction.resultEvent?.tool_output_failed) return true;
  return hasStructuredFailure(interaction.resultEvent?.tool_output_text);
}

/**
 * Bounds for the inline preview of a failure the work stopped on, shown without
 * a click. Two head lines because the head matters for a one-line megabyte JSON
 * error or a stack trace headed at the top; eight tail lines for a shell
 * error's last words; 4 KB cap so one `make test-ci` log of 10k lines cannot
 * dominate. One failure predicate drives group exclusion, error styling, the
 * `exit N` chip and this preview; dropped and orphan results are not in it,
 * because their "output" is a placeholder, not error text. Rendering
 * unbounded output stays rejected. Failure previews are `role="note"`, never
 * `role="alert"`: alerting on every historical failure is hostile to screen
 * readers.
 */
const TOOL_OUTPUT_PREVIEW_HEAD_LINES = 2;
const TOOL_OUTPUT_PREVIEW_TAIL_LINES = 8;
const TOOL_OUTPUT_PREVIEW_MAX_CHARS = 4096;

function boundToolOutputPreview(text: string): string {
  const lines = text.split("\n");
  let preview: string;
  if (lines.length <= TOOL_OUTPUT_PREVIEW_HEAD_LINES + TOOL_OUTPUT_PREVIEW_TAIL_LINES + 1) {
    preview = text;
  } else {
    const head = lines.slice(0, TOOL_OUTPUT_PREVIEW_HEAD_LINES);
    const tail = lines.slice(-TOOL_OUTPUT_PREVIEW_TAIL_LINES);
    const elided = lines.length - head.length - tail.length;
    preview = [...head, `… ${elided} more lines …`, ...tail].join("\n");
  }
  return preview.length > TOOL_OUTPUT_PREVIEW_MAX_CHARS
    ? `${preview.slice(0, TOOL_OUTPUT_PREVIEW_MAX_CHARS)}\n… truncated …`
    : preview;
}

/**
 * A failed command's output is not re-derivable, so the collapsed row shows a
 * bounded preview without a click. Head lines are kept as well as tail lines:
 * an exception heading or a single-line megabyte JSON error would be lost
 * entirely to a pure tail.
 */
export function getFailurePreview(interaction: ToolInteraction): string | null {
  if (!isToolInteractionFailed(interaction)) return null;
  const raw = interaction.resultEvent?.tool_output_text;
  if (!raw) return null;
  const parsed = parseLonghouseOutput(raw);
  const text = ((parsed ? parsed.output : raw) || "").trim();
  if (!text) return null;
  return boundToolOutputPreview(text);
}

const AGENT_LAUNCH_TOOLS = new Set([
  "agent",
  "task",
  "spawn_agent",
  "subagent",
  "invoke_subagent",
  "swarm",
]);

function isAgentLaunchBoilerplate(interaction: ToolInteraction, text: string): boolean {
  const names = [interaction.toolName, interaction.presentation?.tool_name]
    .filter(Boolean)
    .map((n) => String(n).trim().toLowerCase());
  const isAgentTool = names.some((n) => AGENT_LAUNCH_TOOLS.has(n));
  if (!isAgentTool && (interaction.children?.length ?? 0) === 0) return false;
  return /^(?:async\s+agent\s+launched|background\s+agent\s+launched|launched(?:\s+successfully)?(?:\.|!|\s|$))/i.test(text);
}

/**
 * A running call's output so far, bounded like the preview it becomes when it
 * returns, so the well keeps its size across the result landing.
 */
export function getLiveToolOutputPreview(interaction: ToolInteraction): string | null {
  // The live preview carries output on the call; a partial result row may
  // also arrive while the call is still marked running.
  const text = (interaction.callEvent?.tool_output_text || interaction.resultEvent?.tool_output_text || "").trim();
  return text ? boundToolOutputPreview(text) : null;
}

/** Successful tool output shown inline while the row remains collapsed. */
export function getToolOutputPreview(interaction: ToolInteraction): string | null {
  if (isToolInteractionFailed(interaction)) return null;
  const raw = interaction.resultEvent?.tool_output_text;
  if (!raw) return null;
  const parsed = parseLonghouseOutput(raw);
  const text = ((parsed ? parsed.output : raw) || "").trim();
  if (!text) return null;
  if (isAgentLaunchBoilerplate(interaction, text)) return null;
  return boundToolOutputPreview(text);
}

/**
 * Return the provider's human-readable intent, when one was supplied: OMP's
 * `i`/`intent` on any tool, and Claude's `description` on a shell call (on
 * other tools `description` is often the tool's own payload, so it is not
 * read there).
 */
/**
 * True when the row's intent text is a purpose the agent wrote ("Run the
 * driving unit tests"), false when Longhouse built it from the arguments (a
 * path, a pattern, the command's first line). The two read differently: a
 * purpose is prose, a target is literal machine text.
 */
export function isToolIntentAuthored(interaction: ToolInteraction): boolean {
  return Boolean(getToolIntentLabel(interaction)) && interaction.callEvent?.tool_intent_source === "authored";
}

/** True for a call that starts a subagent (Agent, Task, spawn_agent). */
export function isAgentLaunchInteraction(interaction: ToolInteraction): boolean {
  const names = [interaction.toolName, interaction.presentation?.tool_name]
    .filter((n): n is string => typeof n === "string")
    .map((n) => n.toLowerCase());
  return names.some((n) => AGENT_LAUNCH_TOOLS.has(n));
}

/**
 * The literal target behind a purpose row (the command, the path), for the
 * row's hover title. Null when the arguments carry neither.
 */
export function getToolTargetText(interaction: ToolInteraction): string | null {
  const target = interaction.callEvent?.tool_target;
  return typeof target === "string" && target.trim() ? target.trim() : null;
}

export function getToolIntentLabel(interaction: ToolInteraction): string | null {
  const callIntent = interaction.callEvent?.tool_intent;
  return typeof callIntent === "string" && callIntent.trim() ? callIntent.trim() : null;
}

/** A thought the provider withheld and left empty: a marker, not content. */
export function isBareWithheldReasoning(event: AgentEvent): boolean {
  const raw = event.content_text || "";
  const cleaned = (raw.startsWith("Thinking:\n") ? raw.slice("Thinking:\n".length) : raw).trim();
  const isWithheld = Boolean(event.reasoning_withheld) || event.item?.visibility === "withheld";
  return isWithheld && (!cleaned || cleaned === "[Reasoning withheld]");
}

/** A question or approval put to the user: their turn, not the agent's work. */
export function isHumanInteraction(interaction: ToolInteraction): boolean {
  return (
    [interaction.toolName, interaction.presentation?.tool_name].some(
      (name) => name && HUMAN_INTERACTION_TOOLS.has(String(name).toLowerCase()),
    ) || /\b(question|approval|permission)\b/.test(normalizedInteractionIdentity(interaction))
  );
}

/**
 * Completed, attributable calls may join a prose-bounded activity run (two or
 * more become one row; replay of long sessions took 95 visible rows to 25).
 * Running, pending, dropped, orphaned and known-failed calls never join, nor do
 * human-interaction calls (questions, approvals): errors and anything the user
 * must answer stay prominent. A known failure is a failed call state, a nonzero
 * parsed exit, an explicit provider tool-error marker, or an explicit false
 * success/ok; a result with unknown semantics stays completed evidence.
 * Group identity is anchored to the first call and provider identity does not
 * affect grouping, so live state never reshapes an earlier group.
 */
export function isActivityEligible(interaction: ToolInteraction): boolean {
  if (!(interaction.presentation?.tool_name ?? interaction.toolName)) return false;
  if ((interaction.children?.length ?? 0) > 0) return false;
  if (interaction.pairing === "orphan" || interaction.pairing === "pending") return false;
  if (!interaction.resultEvent) return false;
  // A live preview row stays standalone until its durable event replaces it,
  // so the tail stays recognizable as live (see isLivePreviewTimelineItem).
  if (isLivePreviewEvent(interaction.callEvent)) return false;
  if (isToolInteractionDropped(interaction) || isToolInteractionRunning(interaction)) return false;
  if (isToolInteractionFailed(interaction)) return false;
  // A turn-end footer rides on the call or its result; folding that row into a
  // group would hide the footer (matches iOS).
  if (interaction.callEvent?.turn_end || interaction.resultEvent?.turn_end) return false;
  if (isHumanInteraction(interaction)) return false;
  if (isChecklistWriteInteraction(interaction)) return false;
  return true;
}

function activityCategory(interaction: ToolInteraction): ActivityCategory {
  if (isAgentLaunchInteraction(interaction)) return "agent";
  const aggregate = getShellSalience(interaction)?.aggregate ?? interactionAggregate(interaction);
  if (aggregate) return aggregate;
  const identity = normalizedInteractionIdentity(interaction);
  if (/\b(edit|edited|write|patch|replace|notebook|create file|write to file)\b/.test(identity)) return "edit";
  if (/\b(web|browser|fetch|view url|open url|read url)\b/.test(identity)
      || /\b(webfetch|websearch|searchweb|readurlcontent)\b/.test(identity)) return "view";
  if (interaction.presentation?.mcp_namespace || /\b(agent|task|subagent|invoke|called)\b/.test(identity)) return "call";
  return "run";
}

/**
 * Edit-category membership. Diff stats are only meaningful for edits, so
 * render paths gate on this rather than on "the input happens to have a path".
 */
export function isEditInteraction(interaction: ToolInteraction): boolean {
  return activityCategory(interaction) === "edit";
}

/** Distinct edited files named in a collapsed summary before overflow. */
const EDIT_SUMMARY_VISIBLE_FILES = 2;

/**
 * Header copy: `Edited timelineModel.ts +4 −1 · +1 more · Read 14 · Ran 1`.
 *
 * Edits name their files instead of collapsing to a bare count — a file change
 * is the work product and must be legible without expanding.
 */
export function formatActivitySummary(interactions: ToolInteraction[]): string {
  const counts = Object.fromEntries(ACTIVITY_SUMMARY_ORDER.map((category) => [category, 0])) as Record<ActivityCategory, number>;
  const runOperations = new Map<string, { label: string; count: number }>();
  // Deduplicated by path, first-seen order. A file list is a set, so the shell
  // first-plus-last bracket does not apply: `A, B, A` must not render `A · A`.
  const editFiles = new Map<string, string>();
  let unnamedEdits = 0;
  let unnamedRuns = 0;
  for (const interaction of interactions) {
    const category = activityCategory(interaction);
    if (category === "edit") {
      counts.edit += 1;
      const stat = getEditStat(interaction);
      const label = formatEditStat(stat);
      if (!label || !stat.filePath) {
        unnamedEdits += 1;
        continue;
      }
      // First write of a path wins its label; later edits fold into the count.
      if (!editFiles.has(stat.filePath)) editFiles.set(stat.filePath, label);
      continue;
    }
    if (category !== "run") {
      counts[category] += 1;
      continue;
    }
    const shellSummary = interaction.presentation?.shell_summary;
    if (!shellSummary || shellSummary.confidence === "opaque" || shellSummary.operations.length === 0) {
      unnamedRuns += 1;
      continue;
    }
    for (const operation of shellSummary.operations) {
      const existing = runOperations.get(operation.key);
      if (existing) {
        existing.count += Math.max(1, operation.count);
      } else {
        runOperations.set(operation.key, {
          label: operation.label,
          count: Math.max(1, operation.count),
        });
      }
    }
  }

  const parts: string[] = [];
  for (const category of ACTIVITY_SUMMARY_ORDER) {
    if (category === "edit") {
      if (counts.edit === 0) continue;
      const labels = [...editFiles.values()];
      if (labels.length === 0) {
        parts.push(`${ACTIVITY_SUMMARY_LABEL.edit} ${counts.edit}`);
        continue;
      }
      const visible = labels.slice(0, EDIT_SUMMARY_VISIBLE_FILES);
      const hidden = labels.length - visible.length + unnamedEdits;
      if (hidden > 0) visible.push(`+${hidden} more`);
      parts.push(`${ACTIVITY_SUMMARY_LABEL.edit} ${visible.join(" · ")}`);
      continue;
    }
    if (category !== "run") {
      if (counts[category] > 0) {
        parts.push(
          `${ACTIVITY_SUMMARY_LABEL[category]} ${counts[category]} ${pluralizeNoun(category, counts[category])}`,
        );
      }
      continue;
    }
    const operations = [...runOperations.values()];
    if (operations.length === 0) {
      if (unnamedRuns > 0) parts.push(`Ran ${unnamedRuns} ${pluralizeNoun("run", unnamedRuns)}`);
      continue;
    }
    const visibleOperations = operations.length > 2
      ? [operations[0], operations[operations.length - 1]]
      : operations;
    const visible = visibleOperations.map((operation) =>
      operation.count > 1 ? `${operation.label} ×${operation.count}` : operation.label,
    );
    const hiddenDistinct = Math.max(0, operations.length - visible.length);
    if (hiddenDistinct > 0) visible.push(`${hiddenDistinct} more`);
    if (unnamedRuns > 0) visible.push(`${unnamedRuns} other ${pluralizeNoun("run", unnamedRuns)}`);
    parts.push(`Ran ${joinWithAnd(visible)}`);
  }
  // Natural phrasing across categories ("Ran 1 command, waited 6 times"),
  // never a dot-joined fragment list: only the first segment keeps its
  // capitalized verb, everything after reads as a clause continuation.
  return parts.map((part, index) => (index === 0 ? part : lowerFirst(part))).join(", ");
}

export function splitExplorationOverflow<T>(
  interactions: T[],
  visible = EXPLORATION_OVERFLOW_VISIBLE,
): { earlier: T[]; latest: T[] } {
  if (interactions.length <= visible) {
    return { earlier: [], latest: interactions };
  }
  return {
    earlier: interactions.slice(0, interactions.length - visible),
    latest: interactions.slice(interactions.length - visible),
  };
}

/** Back-compat display info with CSS color strings for inline styles. */
export function getToolDisplayInfo(toolName: string): {
  icon: string;
  color: string;
  displayName: string;
  mcpNamespace?: string;
  tier: ToolTier;
} {
  const info: ResolvedToolInfo = resolveToolInfo(toolName);
  return {
    icon: info.icon,
    color: colorTokenToCss(info.color),
    displayName: info.label,
    mcpNamespace: info.mcpNamespace,
    tier: info.tier,
  };
}

export function getInteractionDisplayInfo(interaction: ToolInteraction): {
  icon: string;
  color: string;
  displayName: string;
  mcpNamespace?: string;
  tier: ToolTier;
} {
  const presentation = interaction.presentation;
  if (!presentation) return getToolDisplayInfo(interaction.toolName);
  return {
    icon: presentation.icon,
    color: colorTokenToCss(presentation.color as ToolColorToken),
    displayName: presentation.label,
    mcpNamespace: presentation.mcp_namespace ?? undefined,
    tier: presentation.tier,
  };
}

function buildTimelineSeam(item: AgentSessionProjectionItem): TimelineSeam {
  const childOrigin = item.origin_label || "Local";
  const parentOrigin = item.parent_origin_label || "earlier sync";

  if (item.continuation_kind === "continuation") {
    return {
      key: `seam:${item.session_id}:${item.timestamp}`,
      sessionId: item.session_id,
      label: `Continued on ${childOrigin}`,
      description: `Moved from ${parentOrigin}`,
      timestamp: item.timestamp,
    };
  }

  if (item.continuation_kind === "cloud" && item.parent_continuation_kind === "cloud") {
    return {
      key: `seam:${item.session_id}:${item.timestamp}`,
      sessionId: item.session_id,
      label: "Continuation begins",
      description: "Everything below branches from the earlier continuation at this saved split point.",
      timestamp: item.timestamp,
    };
  }

  if (item.continuation_kind === "cloud") {
    return {
      key: `seam:${item.session_id}:${item.timestamp}`,
      sessionId: item.session_id,
      label: "Continuation begins",
      description: `Synced ${parentOrigin} history above. New continuation messages below.`,
      timestamp: item.timestamp,
    };
  }

  return {
    key: `seam:${item.session_id}:${item.timestamp}`,
    sessionId: item.session_id,
    label: `${childOrigin} branch begins`,
    description: `Everything below continues on ${childOrigin} from the saved split point in ${parentOrigin}.`,
    timestamp: item.timestamp,
  };
}

function actionLabel(kind: string): string {
  if (kind === "turn_interrupted") return "User interrupted the turn";
  return "Session action";
}

function buildTimelineAction(item: AgentSessionProjectionItem): TimelineAction | null {
  if (!item.action) return null;
  return {
    key: item.action.id || `action:${item.session_id}:${item.timestamp}`,
    action: item.action,
    label: actionLabel(item.action.kind),
    timestamp: item.timestamp,
  };
}

export function parseLonghouseOutput(
  text: string,
): {
  wallTime: string | null;
  exitCode: number | null;
  output: string;
} | null {
  const normalized = text.replace(/\r\n/g, "\n");
  const lines = normalized.split("\n");
  let index = 0;
  let sawWrapperMetadata = false;
  let wallTime: string | null = null;
  let exitCode: number | null = null;

  if (lines[index]?.startsWith("Chunk ID: ")) {
    sawWrapperMetadata = true;
    index += 1;
  }

  const wallMatch = lines[index]?.match(/^Wall time: ([\d.]+) seconds$/);
  if (wallMatch) {
    sawWrapperMetadata = true;
    wallTime = `${wallMatch[1]}s`;
    index += 1;
  }

  const exitMatch = lines[index]?.match(/^Process exited with code (-?\d+)$/);
  if (exitMatch) {
    sawWrapperMetadata = true;
    exitCode = parseInt(exitMatch[1], 10);
    index += 1;
  }

  if (/^Original token count: \d+$/.test(lines[index] ?? "")) {
    sawWrapperMetadata = true;
    index += 1;
  }

  if (lines[index] !== "Output:" || !sawWrapperMetadata) {
    return null;
  }

  return {
    wallTime,
    exitCode,
    output: lines.slice(index + 1).join("\n"),
  };
}

function nonEmptyText(value: string | null | undefined): string {
  return (value || "").trim();
}

export function shouldRenderTranscriptPreview(
  preview: AgentSession["transcript_preview"] | null | undefined,
): boolean {
  return Boolean(preview && nonEmptyText(preview.text) && !preview.is_stale);
}

/** The kind a preview is, for servers that do not send `kind`. */
export function transcriptPreviewKind(
  preview: NonNullable<AgentSession["transcript_preview"]>,
): "reply" | "thinking" | "tool" | "subagent" {
  return preview.kind ?? (preview.tool_name ? "tool" : "reply");
}

/** A row built from the live transcript preview rather than a durable event.
 *  Durable ids are catalog strings or positive integers; the preview's
 *  synthetic events above carry a non-positive number. */
export function isLivePreviewEvent(event: AgentEvent | null | undefined): boolean {
  if (!event) return false;
  // Native clients build preview rows with `synthetic:` ids and mark their origin.
  if (event.event_origin === "live_provisional") return true;
  if (typeof event.id === "string" && event.id.startsWith("synthetic:")) return true;
  return typeof event.id === "number" && event.id <= 0;
}

export function isLivePreviewTimelineItem(item: TimelineItem): boolean {
  // A live thinking preview renders as a reasoning row; it is the provider
  // answering now just as a live reply is.
  if (item.kind === "message" || item.kind === "reasoning") return isLivePreviewEvent(item.event);
  if (item.kind === "tool") return isLivePreviewEvent(item.interaction.callEvent);
  return false;
}

export function isToolInteractionDropped(interaction: ToolInteraction): boolean {
  return interaction.callEvent?.tool_call_state === "dropped";
}

export function isToolInteractionRunning(interaction: ToolInteraction): boolean {
  return interaction.callEvent?.tool_call_state === "running";
}

export function getToolInputRecord(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null;
}

export function formatToolInput(value: unknown): string | null {
  if (value == null) return null;
  if (typeof value === "string") return value;
  const serialized = JSON.stringify(value, null, 2);
  return serialized ?? String(value);
}

function formatDurationMs(diffMs: number): string {
  if (diffMs < 1000) return `${diffMs}ms`;
  return `${(diffMs / 1000).toFixed(1)}s`;
}

export function getToolDuration(callEvent: AgentEvent | null, resultEvent: AgentEvent | null): string | null {
  if (!callEvent || !resultEvent) return null;

  const diffMs = parseUTC(resultEvent.timestamp).getTime() - parseUTC(callEvent.timestamp).getTime();
  if (diffMs <= 0) return null;
  return formatDurationMs(diffMs);
}

/**
 * A group row's right column, matching item 3's row vocabulary: the group's
 * total duration when every member call timed cleanly, else the time of its
 * last call (never a fabricated total from partial data).
 */
export function getActivityGroupTiming(group: ActivityGroup): { duration: string | null; time: string } {
  let totalMs = 0;
  let allTimed = group.interactions.length > 0;
  for (const interaction of group.interactions) {
    const diffMs = interaction.callEvent && interaction.resultEvent
      ? parseUTC(interaction.resultEvent.timestamp).getTime() - parseUTC(interaction.callEvent.timestamp).getTime()
      : null;
    if (diffMs != null && diffMs > 0) {
      totalMs += diffMs;
    } else {
      allTimed = false;
    }
  }
  const last = group.interactions[group.interactions.length - 1];
  return {
    duration: allTimed && totalMs > 0 ? formatDurationMs(totalMs) : null,
    time: formatTime(last.timestamp),
  };
}

/**
 * Short one-line label for a tool call: the served tool_intent, else the
 * start of its output.
 */
export function getToolSummary(interaction: ToolInteraction): string {
  // The server serves every call's one-line text (tool_intent): the agent's
  // purpose when it wrote one, else what the arguments say, for every
  // provider's spelling. Clients render it and never re-derive it.
  const intent = getToolIntentLabel(interaction);
  if (intent) return intent;

  if ((getShellSalience(interaction)?.aggregate ?? interactionAggregate(interaction)) === "wait") {
    return "";
  }

  const output = interaction.resultEvent?.tool_output_text;
  if (output) {
    const parsed = parseLonghouseOutput(output);
    const raw = parsed ? parsed.output : output;
    return raw.slice(0, 120).replace(/\n/g, " ");
  }

  return "";
}

export function getToolExitCode(interaction: ToolInteraction): number | null {
  if (!interaction.resultEvent?.tool_output_text) return null;
  return parseLonghouseOutput(interaction.resultEvent.tool_output_text)?.exitCode ?? null;
}

/**
 * A read-time lens only: raw evidence is untouched and the server never
 * synthesizes an assistant event for it.
 * Markdown for a final-answer tool call, or null when this is an ordinary tool
 * call (or a final-answer call carrying no payload yet, which still deserves a
 * visible in-flight row).
 */
function finalAnswerText(interaction: ToolInteraction): string | null {
  const toolName = interaction.presentation?.tool_name ?? interaction.toolName;
  if (!isFinalAnswerTool(toolName)) return null;
  return formatFinalAnswer(interactionInput(interaction));
}

/** A system row that carries a structured provider notice worth showing. */
function isSystemNotice(event: AgentEvent): boolean {
  return (
    event.role === "system" &&
    (Boolean(event.task_notification) ||
      (event.waiting_background_agents != null && event.waiting_background_agents > 0) ||
      Boolean(event.api_error) ||
      Boolean(event.machine_sleep))
  );
}

function hasVisibleMessageContent(event: AgentEvent): boolean {
  if (event.role === "user") return true;
  return (
    (event.content_text ?? "").trim().length > 0 ||
    (event.media_refs?.length ?? 0) > 0 ||
    Boolean(event.turn_end) ||
    Boolean(event.api_error)
  );
}

/**
 * Drop provisional tool-start rows (`item.kind === "tool_start"`) whose
 * complete call row is present, or whose live call the stream drew: a start
 * says less than either (trimmed args, no output). The server does the same
 * within one read, but rows the client cached before a delta read can outlive
 * it.
 */
export function dropSupersededToolStarts(
  projectionItems: AgentSessionProjectionItem[],
): AgentSessionProjectionItem[] {
  const completeCallIds = new Set<string>();
  let hasStart = false;
  for (const projectionItem of projectionItems) {
    const event = projectionItem.kind === "event" ? projectionItem.event : null;
    if (!event || event.role !== "assistant" || !event.tool_name || !event.tool_call_id) continue;
    if (event.item?.kind === "tool_start") hasStart = true;
    else completeCallIds.add(event.tool_call_id);
  }
  if (!hasStart || completeCallIds.size === 0) return projectionItems;
  return projectionItems.filter((projectionItem) => {
    const event = projectionItem.kind === "event" ? projectionItem.event : null;
    return !(
      event?.item?.kind === "tool_start" &&
      event.tool_call_id != null &&
      completeCallIds.has(event.tool_call_id)
    );
  });
}

/** The background task a notice reports on, when its notices can share one row. */
function noticeTaskId(notice: unknown): string {
  const taskId = notice && typeof notice === "object" ? (notice as Record<string, unknown>).task_id : null;
  return typeof taskId === "string" ? taskId.trim() : "";
}

/** The notice's batched items, when every one is about the notice's own task. */
function sameTaskBatch(event: AgentEvent): boolean {
  const notice = event.task_notification as Record<string, unknown> | null | undefined;
  const extra = notice?.additional_items;
  return Array.isArray(extra) && extra.length > 0 && extra.every((item) => noticeTaskId(item) === noticeTaskId(notice));
}

function taskStreamKey(event: AgentEvent): string | null {
  const notice = event.task_notification as Record<string, unknown> | null | undefined;
  if (!notice) return null;
  // A batch about several tasks keeps its own "N tasks updated" row.
  if (Array.isArray(notice.additional_items) && notice.additional_items.length > 0 && !sameTaskBatch(event)) return null;
  const taskId = noticeTaskId(notice);
  // `*` is Antigravity's "every task stopped"; orphan ids name a restart, not a task.
  if (!taskId || taskId === "*" || taskId.startsWith("__orphan_summary__")) return null;
  return taskId;
}

/**
 * One row per background task: a Monitor that fires 33 times between two
 * pieces of work is one row, not 33. Notices of other tasks may sit between a
 * task's notices; any other row (a message, a call, a thought) ends every
 * group, so no notice moves past work that came after it. The row stays at
 * the task's first notice, and each member's selection opens it.
 */
type CompactionItem = Extract<TimelineItem, { kind: "compaction" }>;

/**
 * One compaction, one row: records that share the provider's key (Claude's
 * boundary and the summary it resumed from) fold into the first one's row,
 * every record kept in order.
 */
function foldCompaction(item: CompactionItem, event: AgentEvent): CompactionItem {
  return { ...item, parts: [...(item.parts ?? []), event] };
}

function groupTaskStreams(items: TimelineItem[], eventIdToSelectionKey: Map<AgentEventId, string>): TimelineItem[] {
  const out: TimelineItem[] = [];
  let open = new Map<string, number>();
  for (const item of items) {
    if (item.kind !== "provider_notification") {
      open = new Map();
      out.push(item);
      continue;
    }
    const key = taskStreamKey(item.event);
    const at = key === null ? undefined : open.get(key);
    if (key === null || at === undefined) {
      if (key !== null) open.set(key, out.length);
      // One record carrying several events of one Monitor is already a stream.
      out.push(key !== null && sameTaskBatch(item.event) ? { ...item, stream: [item.event] } : item);
      continue;
    }
    const head = out[at] as Extract<TimelineItem, { kind: "provider_notification" }>;
    out[at] = { ...head, stream: [...(head.stream ?? [head.event]), item.event] };
    eventIdToSelectionKey.set(item.event.id, `provider_notification:${head.event.id}`);
  }
  return out;
}

/** Consecutive all-tasks-stopped notices from one provider flush become one seam disclosure. */
function groupSystemNotices(items: TimelineItem[], eventIdToSelectionKey: Map<AgentEventId, string>): TimelineItem[] {
  const out: TimelineItem[] = [];
  for (const item of items) {
    if (
      item.kind === "provider_notification" &&
      isAntigravityAllTasksStopped(item.event.task_notification as Record<string, unknown> | null | undefined)
    ) {
      const previous = out[out.length - 1];
      if (
        previous?.kind === "provider_notification" &&
        isAntigravityAllTasksStopped(previous.event.task_notification as Record<string, unknown> | null | undefined)
      ) {
        out[out.length - 1] = {
          ...previous,
          stream: [...(previous.stream ?? [previous.event]), item.event],
        };
        eventIdToSelectionKey.set(item.event.id, `provider_notification:${previous.event.id}`);
        continue;
      }
    }
    out.push(item);
  }
  return out;
}

/** Two clocks stamp a turn's end and its agents' writes. */
const AGENT_OUT_SLACK_MS = 5_000;

/**
 * Turn ends that say how many agents of the turn were still out, where the
 * provider's own record does not. Antigravity ends a turn's loop to wait on its
 * subagents and writes nothing of them, so the row read as a finished turn
 * while its clock ran on.
 */
function withAgentsOut(items: AgentSessionProjectionItem[], subagents: readonly SubagentChild[]): AgentSessionProjectionItem[] {
  if (subagents.length === 0) return items;
  const at = (stamp: string | null | undefined) => (stamp ? parseUTC(stamp).getTime() : Number.NaN);
  let turnStartMs = Number.NaN;
  return items.map((item) => {
    const event = item.event;
    if (event?.role === "user" && !event.interaction_kind) turnStartMs = at(event.timestamp);
    const end = event?.turn_end;
    if (!event || !end || end.pending_background || end.pending_background_agents != null) return item;
    const endMs = at(end.ended_at);
    const out = subagents.filter((agent) => {
      const startedMs = at(agent.started_at);
      return !agent.parent_agent_id && startedMs >= turnStartMs && startedMs <= endMs && at(agent.last_activity_at) > endMs + AGENT_OUT_SLACK_MS;
    }).length;
    return out > 0 ? { ...item, event: { ...event, turn_end: { ...end, pending_background_agents: out } } } : item;
  });
}

export function buildTimelineModel(
  rawProjectionItems: AgentSessionProjectionItem[],
  subagents: readonly SubagentChild[] = [],
): TimelineModel {
  const projectionItems = withAgentsOut(dropSupersededToolStarts(rawProjectionItems), subagents);
  const byCallId = new Map<string, ToolInteraction>();
  const byCallEventId = new Map<AgentEventId, ToolInteraction>();
  const fifoQueue: ToolInteraction[] = [];
  const absorbedResultIds = new Set<AgentEventId>();
  const eventIdToSelectionKey = new Map<AgentEventId, string>();
  const events: AgentEvent[] = [];

  // Pass 1: collect events and pair assistant→tool_result by (session_id, tool_call_id).
  // FIFO is only for legacy rows with no tool_call_id. Never persist a batch id
  // for the UI or scrape a provider TUI's grouped summary line: those are not
  // transcript events, and grouping is always derived here at read time.
  // The iOS transcript has no pairing code of its own: it runs this model.
  // Scoping to the segment session and resetting the FIFO queue on seam boundaries
  // prevents tool calls from ever pairing across a cross-device continuation seam.
  // A result can stand before its call. OMP over a Cursor model writes a call
  // only when the whole reply ends, so a background job that finished meanwhile
  // is already in the file (2026-12-31). That result is the job's own output:
  // it settles the call, and the row written with the call ("moved to the
  // background") only restates how the job began.
  const earlyResults = new Map<string, AgentEvent>();
  const settledEarly = new Set<ToolInteraction>();
  const settle = (interaction: ToolInteraction, result: AgentEvent, sessionId: string) => {
    interaction.resultEvent = result;
    // A Workflow run is named only in the result, so binding needs the
    // result in hand: the call alone cannot say which run it launched.
    if (subagents.length > 0) {
      const children = childrenForToolCall(subagents, {
        sessionId,
        toolCallId: interaction.callEvent?.tool_call_id,
        toolOutputText: result.tool_output_text,
      });
      if (children.length > 0) interaction.children = children;
    }
  };
  const absorb = (interaction: ToolInteraction, result: AgentEvent) => {
    absorbedResultIds.add(result.id);
    eventIdToSelectionKey.set(result.id, `tool:${interaction.key}`);
  };
  for (const projectionItem of projectionItems) {
    if (projectionItem.kind === "seam") {
      fifoQueue.length = 0;
      continue;
    }
    if (projectionItem.kind !== "event" || !projectionItem.event) continue;
    const event = projectionItem.event;
    const scopedCallKey = event.tool_call_id ? `${projectionItem.session_id}:${event.tool_call_id}` : null;
    events.push(event);

    if (event.role === "assistant" && event.tool_name) {
      const key = scopedCallKey ? `id:${scopedCallKey}` : `call:${event.id}`;
      const interaction: ToolInteraction = {
        key,
        toolName: event.tool_name,
        callEvent: event,
        resultEvent: null,
        pairing: event.tool_call_id ? "id" : "pending",
        anchorId: event.id,
        timestamp: event.timestamp,
        presentation: event.tool_presentation ?? null,
      };

      if (subagents.length > 0) {
        const children = childrenForToolCall(subagents, {
          sessionId: projectionItem.session_id,
          toolCallId: event.tool_call_id,
          toolOutputText: null,
        });
        if (children.length > 0) interaction.children = children;
      }

      byCallEventId.set(event.id, interaction);
      eventIdToSelectionKey.set(event.id, `tool:${interaction.key}`);

      if (scopedCallKey) {
        byCallId.set(scopedCallKey, interaction);
        const early = earlyResults.get(scopedCallKey);
        if (early) {
          earlyResults.delete(scopedCallKey);
          settle(interaction, early, projectionItem.session_id);
          absorb(interaction, early);
          settledEarly.add(interaction);
        }
      } else {
        fifoQueue.push(interaction);
      }
    } else if (event.role === "tool") {
      let matched: ToolInteraction | undefined;

      if (scopedCallKey) {
        matched = byCallId.get(scopedCallKey);
      } else {
        matched = fifoQueue.shift();
        if (matched) matched.pairing = "fifo";
      }

      if (matched) {
        if (!settledEarly.has(matched)) settle(matched, event, projectionItem.session_id);
        absorb(matched, event);
      } else {
        if (scopedCallKey) earlyResults.set(scopedCallKey, event);
        eventIdToSelectionKey.set(event.id, `tool:orphan:${event.id}`);
      }
    } else if (isReasoningEvent(event)) {
      eventIdToSelectionKey.set(event.id, `reasoning:${event.id}`);
    } else if (event.interaction_kind === "compaction_boundary") {
      eventIdToSelectionKey.set(event.id, `compaction:${event.id}`);
    } else if (event.interaction_kind === "provider_notification" || isSystemNotice(event)) {
      eventIdToSelectionKey.set(event.id, `provider_notification:${event.id}`);
    } else {
      eventIdToSelectionKey.set(event.id, `message:${event.id}`);
    }
  }

  // Pass 2: flatten projection into a linear timeline of individual items.
  const items: TimelineItem[] = [];
  // A compaction key is the provider's, unique only within its session (a
  // `line:<offset>` or an Antigravity step), so it is scoped to the session
  // like tool pairing: two sessions of a continuation thread never fold.
  const sessionEvents = new Map<string, AgentEvent[]>();
  for (const projectionItem of projectionItems) {
    if (projectionItem.kind !== "event" || !projectionItem.event) continue;
    const held = sessionEvents.get(projectionItem.session_id);
    if (held) held.push(projectionItem.event);
    else sessionEvents.set(projectionItem.session_id, [projectionItem.event]);
  }
  const aliasesBySession = new Map(
    [...sessionEvents].map(([sessionId, sessionRows]) => [sessionId, compactionAliases(sessionRows)] as const),
  );
  const compactionAt = new Map<string, number>();
  const toolItems: ToolInteraction[] = [];

  for (const projectionItem of projectionItems) {
    if (projectionItem.kind === "seam") {
      items.push({ kind: "seam", seam: buildTimelineSeam(projectionItem) });
      continue;
    }

    if (projectionItem.kind === "action") {
      const action = buildTimelineAction(projectionItem);
      if (action) items.push({ kind: "action", action });
      continue;
    }

    const event = projectionItem.event;
    if (!event) continue;
    // Turn ends and non-withheld empty reasoning rows add nothing to read;
    // withheld reasoning renders a compact indicator instead.
    const isWithheldReasoning =
      Boolean(event.reasoning_withheld) || event.item?.visibility === "withheld";
    if (event.item?.kind === "turn_end" && !event.content_text) continue;
    if (event.item?.kind === "reasoning" && !event.content_text && !isWithheldReasoning) continue;
    if (isReasoningEvent(event)) {
      // Older rows carry no `item`: an empty thought with no withheld mark is
      // noise whether or not the host stamped its kind (matches iOS).
      if (!isWithheldReasoning && !stripLegacyReasoningPrefix(event.content_text ?? "").replace(/^Thinking:/, "").trim()) continue;
      items.push({ kind: "reasoning", event });
      continue;
    }
    if (event.interaction_kind === "compaction_boundary") {
      const sessionKey = compactionKey(event, aliasesBySession.get(projectionItem.session_id) ?? new Map());
      const key = sessionKey == null ? null : `${projectionItem.session_id}:${sessionKey}`;
      const at = key == null ? undefined : compactionAt.get(key);
      if (at === undefined) {
        if (key != null) compactionAt.set(key, items.length);
        items.push({ kind: "compaction", event });
        continue;
      }
      const item = items[at] as CompactionItem;
      const folded = foldCompaction(item, event);
      items[at] = folded;
      // Every record of the compaction opens its one row.
      eventIdToSelectionKey.set(event.id, `compaction:${folded.event.id}`);
      continue;
    }
    if (event.interaction_kind === "provider_notification") {
      items.push({ kind: "provider_notification", event });
      continue;
    }
    // A system row carrying a structured notice (task notification, waiting
    // agents, API error) is a provider notification even when the parser left
    // `interaction_kind` unset; every other system row stays hidden.
    if (event.role === "system") {
      if (isSystemNotice(event)) items.push({ kind: "provider_notification", event });
      continue;
    }
    if (event.role === "tool" && absorbedResultIds.has(event.id)) continue;

    if (event.role === "user") {
      const previous = items[items.length - 1];
      if (previous?.kind === "message" && isUserMessageFragment(previous.event.id, event.id)) {
        items[items.length - 1] = {
          kind: "message",
          event: {
            ...previous.event,
            content_text: joinMessageParts(previous.event.content_text, event.content_text),
          },
        };
        eventIdToSelectionKey.set(event.id, `message:${previous.event.id}`);
        continue;
      }
      items.push({ kind: "message", event });
      continue;
    }

    if (event.role === "assistant" && event.tool_name) {
      const interaction = byCallEventId.get(event.id);
      if (!interaction) continue;
      const prose = (event.content_text || "").trim();
      // A schema-constrained agent returns by calling a final-answer tool: the
      // input is the answer and the result is a bare ack. Render the payload as
      // the closing message so a finished session does not read as truncated.
      const finalAnswer = finalAnswerText(interaction);
      if (finalAnswer !== null) {
        // One row, not two: the synthesized message reuses the call event's id,
        // so co-located prose has to join it rather than claim the same id.
        items.push({
          kind: "message",
          event: {
            ...event,
            content_text: prose ? `${prose}\n\n${finalAnswer}` : finalAnswer,
            tool_name: null,
            tool_input_json: null,
            tool_call_id: null,
          },
        });
        eventIdToSelectionKey.set(event.id, `message:${event.id}`);
        if (interaction.resultEvent) {
          eventIdToSelectionKey.set(interaction.resultEvent.id, `message:${event.id}`);
        }
        continue;
      }
      // Prose co-located on a tool-call event is a visible boundary (matches iOS).
      if (prose) {
        items.push({
          kind: "message",
          event: { ...event, tool_name: null, tool_input_json: null, tool_call_id: null },
        });
      }
      items.push({ kind: "tool", interaction });
      toolItems.push(interaction);
      continue;
    }

    if (event.role === "tool") {
      const interaction: ToolInteraction = {
        key: `orphan:${event.id}`,
        toolName: event.tool_name ?? "tool",
        callEvent: null,
        resultEvent: event,
        pairing: "orphan",
        anchorId: event.id,
        timestamp: event.timestamp,
        presentation: null,
      };
      items.push({ kind: "tool", interaction });
      toolItems.push(interaction);
      continue;
    }

    // An assistant row with no text, no media and no turn footer reads as a
    // blank bubble; drop it (matches iOS). A row that carries any of those stays.
    if (!hasVisibleMessageContent(event)) continue;
    items.push({ kind: "message", event });
  }

  // Pass 3: collapse runs of 2+ completed tools into one prose-bounded activity
  // row. Live, failed, orphaned, and human-interaction tools remain prominent.
  const groupedItems: TimelineItem[] = [];
  const activityGroups: ActivityGroup[] = [];
  const groupByInteractionKey = new Map<string, ActivityGroup>();

  let buffer: ToolInteraction[] = [];
  // The turn's one visible "Reasoning withheld" marker, when it first shows
  // up inside a run, waits here and lands right after that run.
  let deferredMarker: TimelineItem | null = null;
  // Selection key of the turn's one visible marker; null until one is kept.
  let keptMarkerKey: string | null = null;

  const flush = () => {
    if (buffer.length === 0) return;
    const marker = deferredMarker;
    deferredMarker = null;
    pushRun();
    if (marker) groupedItems.push(marker);
  };

  const pushRun = () => {
    if (buffer.length === 1) {
      groupedItems.push({ kind: "tool", interaction: buffer[0] });
    } else {
      const group: ActivityGroup = {
        key: `activity:${buffer[0].anchorId}`,
        interactions: [...buffer],
        timestamp: buffer[0].timestamp,
        anchorId: buffer[0].anchorId,
      };
      groupedItems.push({ kind: "activity_group", group });
      activityGroups.push(group);
      for (const interaction of buffer) {
        groupByInteractionKey.set(interaction.key, group);
      }
    }
    buffer = [];
  };

  for (const item of items) {
    if (item.kind === "tool" && isActivityEligible(item.interaction)) {
      buffer.push(item.interaction);
      continue;
    }
    if ((item.kind === "message" && item.event.role === "user") || item.kind === "seam") {
      keptMarkerKey = null;
    }
    // Some providers (Claude Opus) write an empty, withheld thought before
    // nearly every call. A turn shows one "Reasoning withheld" marker, on web
    // and iOS alike; the rest fold away so they neither repeat nor split a run
    // of calls into a row each. Inside a run, the turn's first marker moves to
    // the run's end. A link to a folded one opens the run it sat in, or the
    // turn's marker.
    if (item.kind === "reasoning" && isBareWithheldReasoning(item.event)) {
      if (keptMarkerKey !== null) {
        eventIdToSelectionKey.set(
          item.event.id,
          buffer.length > 0 ? `tool:${buffer[buffer.length - 1].key}` : keptMarkerKey,
        );
        continue;
      }
      keptMarkerKey = `reasoning:${item.event.id}`;
      if (buffer.length > 0) {
        deferredMarker = item;
        continue;
      }
    }
    flush();
    groupedItems.push(item);
  }
  flush();
  const rawStreamedItems = groupSystemNotices(
    groupTaskStreams(groupedItems, eventIdToSelectionKey),
    eventIdToSelectionKey,
  );

  // When a turn_end already carries `pending_background_agents === N`, the
  // immediately following "Waiting for N background agents to finish" row from
  // the exact same turn_duration record is redundant; suppress it so both web
  // and iOS render one honest boundary. Later count changes still render.
  const turnEndOf = (item: TimelineItem | undefined) => {
    if (!item) return null;
    if (item.kind === "message") return item.event.turn_end ?? null;
    if (item.kind === "tool") return item.interaction.resultEvent?.turn_end ?? item.interaction.callEvent?.turn_end ?? null;
    if (item.kind === "activity_group") {
      for (let i = item.group.interactions.length - 1; i >= 0; i -= 1) {
        const te = item.group.interactions[i].resultEvent?.turn_end ?? item.group.interactions[i].callEvent?.turn_end;
        if (te) return te;
      }
    }
    return null;
  };
  const streamedItems: TimelineItem[] = [];
  for (const item of rawStreamedItems) {
    if (
      item.kind === "provider_notification" &&
      !item.event.task_notification &&
      typeof item.event.waiting_background_agents === "number" &&
      item.event.waiting_background_agents > 0
    ) {
      const prev = streamedItems[streamedItems.length - 1];
      const prevTurnEnd = turnEndOf(prev);
      if (
        prevTurnEnd &&
        prevTurnEnd.pending_background_agents === item.event.waiting_background_agents
      ) {
        const endMs = Date.parse(prevTurnEnd.ended_at);
        const noticeMs = Date.parse(item.event.timestamp);
        if (!Number.isFinite(endMs) || !Number.isFinite(noticeMs) || Math.abs(noticeMs - endMs) <= 5_000) {
          const prevKey =
            prev.kind === "message"
              ? `message:${prev.event.id}`
              : prev.kind === "tool"
                ? `tool:${prev.interaction.key}`
                : prev.kind === "activity_group"
                  ? `tool:${prev.group.interactions[prev.group.interactions.length - 1].key}`
                  : null;
          if (prevKey) eventIdToSelectionKey.set(item.event.id, prevKey);
          continue;
        }
      }
    }
    streamedItems.push(item);
  }

  // Pass 4: selection map.
  const selectionMap = new Map<string, TimelineSelection>();
  const eventIdToRowId = new Map<AgentEventId, string>();

  for (const item of streamedItems) {
    if (item.kind === "seam" || item.kind === "action") continue;

    if (item.kind === "compaction") {
      // Not selectable, but a link to any of its records lands on its row.
      const rowId = `event-${item.event.id}`;
      for (const member of [item.event, ...(item.parts ?? [])]) eventIdToRowId.set(member.id, rowId);
      continue;
    }

    if (item.kind === "provider_notification") {
      const key = `provider_notification:${item.event.id}`;
      const rowId = `event-${item.event.id}`;
      selectionMap.set(key, { kind: "provider_notification", key, rowId, event: item.event });
      for (const member of item.stream ?? [item.event]) eventIdToRowId.set(member.id, rowId);
      continue;
    }

    if (item.kind === "reasoning") {
      const key = `reasoning:${item.event.id}`;
      const rowId = `event-${item.event.id}`;
      selectionMap.set(key, { kind: "reasoning", key, rowId, event: item.event });
      eventIdToRowId.set(item.event.id, rowId);
      continue;
    }

    if (item.kind === "message") {
      const key = `message:${item.event.id}`;
      const rowId = `event-${item.event.id}`;
      selectionMap.set(key, { kind: "message", key, rowId, event: item.event });
      eventIdToRowId.set(item.event.id, rowId);
      continue;
    }

    if (item.kind === "tool") {
      const key = `tool:${item.interaction.key}`;
      const rowId = `event-${item.interaction.anchorId}`;
      selectionMap.set(key, {
        kind: "tool",
        key,
        rowId,
        interaction: item.interaction,
        parentGroupKey: null,
      });
      if (item.interaction.callEvent) eventIdToRowId.set(item.interaction.callEvent.id, rowId);
      if (item.interaction.resultEvent) eventIdToRowId.set(item.interaction.resultEvent.id, rowId);
      continue;
    }

    const groupKey = `group:${item.group.key}`;
    const rowId = `event-${item.group.anchorId}`;
    selectionMap.set(groupKey, { kind: "activity_group", key: groupKey, rowId, group: item.group });

    for (const interaction of item.group.interactions) {
      const key = `tool:${interaction.key}`;
      selectionMap.set(key, {
        kind: "tool",
        key,
        rowId,
        interaction,
        parentGroupKey: item.group.key,
      });
      if (interaction.callEvent) eventIdToRowId.set(interaction.callEvent.id, rowId);
      if (interaction.resultEvent) eventIdToRowId.set(interaction.resultEvent.id, rowId);
    }
  }

  for (const [eventId, selectionKey] of eventIdToSelectionKey.entries()) {
    if (!eventIdToRowId.has(eventId)) {
      const selection = selectionMap.get(selectionKey);
      if (selection) {
        eventIdToRowId.set(eventId, selection.rowId);
        continue;
      }
      const orphanGroup = selectionKey.startsWith("tool:")
        ? groupByInteractionKey.get(selectionKey.slice("tool:".length))
        : null;
      if (orphanGroup) {
        eventIdToRowId.set(eventId, `event-${orphanGroup.anchorId}`);
      }
    }
  }

  return {
    events,
    items: streamedItems,
    toolItems,
    activityGroups,
    selectionMap,
    eventIdToSelectionKey,
    eventIdToRowId,
  };
}

export function getPreferredSelectionKey(item: TimelineItem): string | null {
  if (item.kind === "seam") return null;
  if (item.kind === "action") return null;
  if (item.kind === "compaction") return null;
  if (item.kind === "provider_notification") return null;
  if (item.kind === "reasoning") return `reasoning:${item.event.id}`;
  if (item.kind === "message") return `message:${item.event.id}`;
  if (item.kind === "tool") return `tool:${item.interaction.key}`;
  return `group:${item.group.key}`;
}

export function timelineItemContainsSelection(item: TimelineItem, selectionKey: string | null): boolean {
  if (!selectionKey) return false;
  if (item.kind === "seam") return false;
  if (item.kind === "action") return false;
  if (item.kind === "compaction") return false;
  if (item.kind === "provider_notification") return selectionKey === `provider_notification:${item.event.id}`;
  if (item.kind === "reasoning") return selectionKey === `reasoning:${item.event.id}`;
  if (item.kind === "message") return selectionKey === `message:${item.event.id}`;
  if (item.kind === "tool") return selectionKey === `tool:${item.interaction.key}`;
  if (selectionKey === `group:${item.group.key}`) return true;
  return item.group.interactions.some((interaction) => selectionKey === `tool:${interaction.key}`);
}

/**
 * An assistant message's phase from the served facts: the provider's own
 * label (`message_phase`) or the normalizer's item fact. Absent means unknown;
 * nothing infers a phase from the text.
 */
export function messagePhase(event: AgentEvent): "commentary" | "final_answer" | null {
  if (event.role !== "assistant") return null;
  if (event.message_phase) return event.message_phase;
  if (event.item?.phase === "commentary") return "commentary";
  if (event.item?.phase === "final") return "final_answer";
  return null;
}

/** A stable identity for one timeline item, shared by web and the iOS embed. */
export function timelineItemIdentity(item: TimelineItem): string {
  switch (item.kind) {
    case "seam":
      return `seam:${item.seam.key}`;
    case "action":
      return `action:${item.action.key}`;
    case "compaction":
      return `compaction:${item.event.id}`;
    case "reasoning":
      return `reasoning:${item.event.id}`;
    case "provider_notification":
      return `provider_notification:${item.event.id}`;
    case "message":
      return `message:${item.event.id}`;
    case "tool":
      return `tool:${item.interaction.key}`;
    case "activity_group":
      return `activity_group:${item.group.key}`;
  }
}

/** A narration leader: a thought, or assistant text the provider marked commentary. */
export function isNarrationLeader(item: TimelineItem): boolean {
  if (item.kind === "reasoning") return true;
  return item.kind === "message" && messagePhase(item.event) === "commentary";
}

/**
 * Narrated steps: a leader (a thought, or commentary text that goes on to
 * call tools) and the tool rows after it, up to the next message or thought,
 * read as one step. Returns the identities of the rows that trail under a
 * leader. Presentation only: rows keep their own keys and order. A question
 * to the user never trails; it stays a full row.
 */
export function narrationTrail(items: readonly TimelineItem[]): Set<string> {
  const trail = new Set<string>();
  let led = false;
  for (const item of items) {
    if (isNarrationLeader(item)) {
      led = true;
      continue;
    }
    const trails =
      item.kind === "activity_group" || (item.kind === "tool" && item.interaction.toolName !== "AskUserQuestion");
    if (led && trails) {
      trail.add(timelineItemIdentity(item));
      continue;
    }
    led = false;
  }
  return trail;
}
