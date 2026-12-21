import type { AgentEvent, AgentEventTurnEnd } from "@/shared/api/agents";
import type { ActivityGroup, SubagentChild, TimelineItem, ToolInteraction } from "@/shared/session/model";
import {
  describeCompaction,
  formatToolInput,
  isBareWithheldReasoning,
  isToolInteractionFailed,
  isToolInteractionRunning,
  narrationTrail,
  timelineItemIdentity,
} from "@/shared/session/model";
import { parseUTC } from "@/shared/lib/dateUtils";
import { hasLiteBodies } from "../liteBodies";
import type { OutboxEntry } from "../OutboxRow";

export type EventFilter = "all" | "messages" | "tools";

/** A pause this long between thoughts earns the later one a time label. */
const THOUGHT_TIME_GAP_MS = 5 * 60_000;

/** Newest rows a live reply's saved row can be among. */
export const REPLY_HANDOFF_WINDOW = 60;

/** Clock skew allowance when comparing a live preview's server timestamp to a send's timestamp. */
export const PREVIEW_CLOCK_SKEW_MS = 5_000;

/** Sends whose preview snapshot (preExistingPreviewsBySendRef) is remembered. */
export const FIRST_SIGHT_LIMIT = 100;

interface TranscriptQuestionOption {
  label: string;
  description: string | null;
}

interface TranscriptQuestion {
  id: string;
  header: string | null;
  question: string;
  options: TranscriptQuestionOption[];
}

export function tier3ItemLabel(item: TimelineItem): string | null {
  if (item.kind === "compaction") {
    return describeCompaction(item.event, item.parts).micro ? "Microcompacted" : "Compacted";
  }
  if (item.kind === "reasoning" && isBareWithheldReasoning(item.event)) {
    return "Reasoning withheld";
  }
  if (item.kind === "provider_notification") {
    if (item.event.waiting_background_agents != null && item.event.waiting_background_agents > 0) {
      return "Waiting on agents";
    }
    if (item.event.api_error) {
      const headline = item.event.api_error.headline?.trim();
      if (headline) return headline;
      return item.event.api_error.retry_attempt != null ? "Retried API error" : "API error";
    }
  }
  return null;
}

export function isTerminalApiError(apiError: Record<string, unknown> | null | undefined): boolean {
  if (!apiError) return false;
  if (typeof apiError.terminal === "boolean") return apiError.terminal;
  if (apiError.stop_reason === "error") return true;
  return apiError.retry_attempt == null;
}

export function isTier3MechanicalItem(item: TimelineItem, index: number, lastProgressIndex: number): boolean {
  if (item.kind === "compaction") {
    return describeCompaction(item.event, item.parts).micro;
  }
  if (item.kind === "reasoning") return isBareWithheldReasoning(item.event);
  if (item.kind === "provider_notification") {
    if (item.event.waiting_background_agents != null && item.event.waiting_background_agents > 0) {
      return true;
    }
    if (item.event.api_error && !isTerminalApiError(item.event.api_error) && index < lastProgressIndex) {
      return true;
    }
  }
  return false;
}

export function resolveTaskNotificationSubagentId(
  taskNotif: NonNullable<AgentEvent["task_notification"]>,
  lookup: ReadonlyMap<string, string>,
): string | null {
  const taskId = typeof taskNotif.task_id === "string" ? taskNotif.task_id.trim() : "";
  if (taskId) {
    const direct = lookup.get(taskId);
    if (direct) return direct;
    const bare = taskId.startsWith("agent-") ? taskId.slice(6) : taskId;
    const fromBare = lookup.get(bare) ?? lookup.get(`agent-${bare}`);
    if (fromBare) return fromBare;
  }
  const toolUseId = typeof taskNotif.tool_use_id === "string" ? taskNotif.tool_use_id.trim() : "";
  if (toolUseId) {
    return lookup.get(`tool:${toolUseId}`) ?? null;
  }
  return null;
}

function timelineItemTimestamp(item: TimelineItem): string {
  return item.kind === "seam"
    ? item.seam.timestamp
    : item.kind === "action"
      ? item.action.timestamp
      : item.kind === "tool"
        ? item.interaction.timestamp
        : item.kind === "activity_group"
          ? item.group.timestamp
          : item.event.timestamp;
}

export function timelineItemTimeMs(item: TimelineItem): number {
  return parseUTC(timelineItemTimestamp(item)).getTime();
}

export function livePreviewSignature(item: TimelineItem): string {
  return `${timelineItemIdentity(item)}@${timelineItemTimestamp(item)}`;
}

/** The React key a send and its transcript echo share. */
export function sendKey(clientRequestId: string): string {
  return `send:${clientRequestId}`;
}

export function outboxEntryIdentity(entry: OutboxEntry): string {
  return entry.clientRequestId ? sendKey(entry.clientRequestId) : entry.key;
}

export function nonEmptyText(value: unknown): string | null {
  if (value == null) return null;
  const text = String(value).trim();
  return text || null;
}

export function isAskUserQuestion(interaction: ToolInteraction): boolean {
  // Claude's question card parses AskUserQuestion's structured questions;
  // another provider's ask tool renders as an ordinary call until its
  // payload is mapped.
  return interaction.toolName === "AskUserQuestion";
}

export function normalizeTranscriptQuestions(
  input: Record<string, unknown> | null | undefined,
): TranscriptQuestion[] {
  if (!input) return [];
  const rawQuestions = Array.isArray(input.questions)
    ? input.questions
    : input.question || input.prompt
      ? [input]
      : [];

  return rawQuestions.flatMap((raw, index): TranscriptQuestion[] => {
    if (!raw || typeof raw !== "object") return [];
    const item = raw as Record<string, unknown>;
    const rawOptions = Array.isArray(item.options)
      ? item.options
      : Array.isArray(item.choices)
        ? item.choices
        : [];
    const options = rawOptions.flatMap((option): TranscriptQuestionOption[] => {
      if (option && typeof option === "object") {
        const optionObject = option as Record<string, unknown>;
        const label = nonEmptyText(optionObject.label ?? optionObject.value ?? optionObject.text);
        if (!label) return [];
        return [
          {
            label,
            description: nonEmptyText(optionObject.description ?? optionObject.detail),
          },
        ];
      }
      const label = nonEmptyText(option);
      return label ? [{ label, description: null }] : [];
    });
    return [
      {
        id: nonEmptyText(item.id ?? item.name ?? item.key) ?? `question-${index + 1}`,
        header: nonEmptyText(item.header ?? item.title),
        question: nonEmptyText(item.question ?? item.prompt ?? item.label) ?? "Answer required",
        options,
      },
    ];
  });
}

export function timelineItemRowId(item: TimelineItem): string | null {
  switch (item.kind) {
    case "seam":
      return `seam-${item.seam.key}`;
    case "action":
      return `action-${item.action.action.event_id ?? item.action.key}`;
    case "compaction":
    case "reasoning":
    case "provider_notification":
    case "message":
      return `event-${item.event.id}`;
    case "tool":
      return `event-${item.interaction.anchorId}`;
    case "activity_group":
      return `event-${item.group.anchorId}`;
  }
}

export function timelineRowTop(rowId: string | null): number | null {
  if (!rowId) return null;
  const row = document.getElementById(rowId);
  return row ? row.getBoundingClientRect().top : null;
}

export function turnEndForInteraction(interaction: ToolInteraction): AgentEventTurnEnd | null | undefined {
  return interaction.resultEvent?.turn_end ?? interaction.callEvent?.turn_end;
}

export function turnEndForGroup(group: ActivityGroup): AgentEventTurnEnd | null | undefined {
  for (let i = group.interactions.length - 1; i >= 0; i -= 1) {
    const turnEnd = turnEndForInteraction(group.interactions[i]);
    if (turnEnd) return turnEnd;
  }
  return null;
}

export function filterTimelineItems(
  items: TimelineItem[],
  eventFilter: EventFilter,
  debouncedSearch: string,
): TimelineItem[] {
  let result = items;

  if (eventFilter === "messages") {
    result = result.filter((item) => item.kind === "message");
  } else if (eventFilter === "tools") {
    result = result.filter((item) => item.kind === "tool" || item.kind === "activity_group");
  }

  if (!debouncedSearch.trim()) return result;

  const query = debouncedSearch.toLowerCase();
  return result.filter((item) => {
    if (item.kind === "seam") {
      return (
        item.seam.label.toLowerCase().includes(query) ||
        item.seam.description.toLowerCase().includes(query)
      );
    }
    if (item.kind === "reasoning") {
      return item.event.content_text?.toLowerCase().includes(query) ?? false;
    }
    if (item.kind === "message") {
      return item.event.content_text?.toLowerCase().includes(query);
    }
    if (item.kind === "action") {
      return (
        item.action.label.toLowerCase().includes(query) ||
        (item.action.action.provider || "").toLowerCase().includes(query)
      );
    }
    if (item.kind === "compaction") {
      return [item.event, ...(item.parts ?? [])].map((record) => record.content_text).some((text) => text?.toLowerCase().includes(query));
    }
    if (item.kind === "provider_notification") {
      return item.event.content_text?.toLowerCase().includes(query) ?? false;
    }
    const interactions =
      item.kind === "activity_group" ? item.group.interactions : [item.interaction];
    return interactions.some((interaction) => {
      if (interaction.toolName.toLowerCase().includes(query)) return true;
      const toolInput = formatToolInput(interaction.callEvent?.tool_input_json);
      if (toolInput?.toLowerCase().includes(query)) {
        return true;
      }
      if (interaction.resultEvent?.tool_output_text?.toLowerCase().includes(query)) return true;
      return false;
    });
  });
}

export function computeNarration(filteredItems: TimelineItem[]) {
  // The grouping is the shared model's (narrationTrail); the clock is this pane's.
  const trail = narrationTrail(filteredItems);
  // A thought carries a time only where the work paused: the first one, and
  // any that starts THOUGHT_TIME_GAP_MS after the previous thought. Steady
  // work reads as one run; a gap reads as "12 min ago".
  const thoughtTimes = new Map<string, string>();
  let lastMs: number | null = null;
  for (const item of filteredItems) {
    if (item.kind !== "reasoning") continue;
    const ms = parseUTC(item.event.timestamp).getTime();
    if (!Number.isFinite(ms)) continue;
    if (lastMs === null || ms - lastMs >= THOUGHT_TIME_GAP_MS) {
      thoughtTimes.set(timelineItemIdentity(item), item.event.timestamp);
    }
    lastMs = ms;
  }
  // A running call is current until the model speaks again after it; one
  // it has moved past is not what the work claim is about.
  const currentRunning = new Set<string>();
  for (let index = filteredItems.length - 1; index >= 0; index -= 1) {
    const item = filteredItems[index];
    if (item.kind === "reasoning" || item.kind === "message") break;
    if (item.kind === "tool" && isToolInteractionRunning(item.interaction)) {
      currentRunning.add(item.interaction.key);
    }
  }
  return { trail, thoughtTimes, currentRunning };
}

export function computeLastProgressIndex(filteredItems: TimelineItem[]): number {
  for (let idx = filteredItems.length - 1; idx >= 0; idx -= 1) {
    const candidate = filteredItems[idx];
    if (candidate.kind === "tool" && !isToolInteractionFailed(candidate.interaction)) {
      return idx;
    }
    if (candidate.kind === "activity_group" || candidate.kind === "compaction") {
      return idx;
    }
    if (candidate.kind === "message" && candidate.event.role === "assistant" && !candidate.event.api_error) {
      return idx;
    }
    if (candidate.kind === "message" && candidate.event.role === "user") {
      return idx;
    }
  }
  return -1;
}

export function computeLastAssistantReplyIndex(filteredItems: TimelineItem[]): number {
  for (let idx = filteredItems.length - 1; idx >= 0; idx -= 1) {
    const candidate = filteredItems[idx];
    if (
      candidate.kind === "message" &&
      candidate.event.role === "assistant" &&
      !candidate.event.api_error &&
      ((candidate.event.content_text ?? "").trim().length > 0 || (candidate.event.media_refs?.length ?? 0) > 0)
    ) {
      return idx;
    }
  }
  return -1;
}

export function buildSubagentTaskMap(
  subagents: readonly SubagentChild[],
  items: TimelineItem[],
): Map<string, string> {
  const map = new Map<string, string>();
  // A swarm can share a tool call. Only a unique match is navigable.
  const ambiguous = new Set<string>();
  const bind = (key: string, sessionId: string) => {
    if (ambiguous.has(key)) return;
    if (map.has(key) && map.get(key) !== sessionId) {
      ambiguous.add(key);
      map.delete(key);
    } else {
      map.set(key, sessionId);
    }
  };
  const addChild = (child: SubagentChild) => {
    const sessionId = child.session_id?.trim();
    if (!sessionId) return;
    const providerSessionId = child.provider_session_id?.trim();
    if (providerSessionId) {
      bind(providerSessionId, sessionId);
      const bare = providerSessionId.startsWith("agent-") ? providerSessionId.slice(6) : providerSessionId;
      bind(bare, sessionId);
      bind(`agent-${bare}`, sessionId);
    }
    const parentToolCallId = child.parent_tool_call_id?.trim();
    if (parentToolCallId) {
      bind(`tool:${parentToolCallId}`, sessionId);
    }
  };
  for (const child of subagents) addChild(child);
  for (const item of items) {
    if (item.kind === "tool") {
      for (const child of item.interaction.children ?? []) addChild(child);
    } else if (item.kind === "activity_group") {
      for (const interaction of item.group.interactions) {
        for (const child of interaction.children ?? []) addChild(child);
      }
    }
  }
  return map;
}

export function hasAnyLiteBodies(items: TimelineItem[]): boolean {
  return items.some((item) =>
    item.kind === "tool"
      ? hasLiteBodies(item.interaction)
      : item.kind === "activity_group"
        ? item.group.interactions.some(hasLiteBodies)
        : false,
  );
}
