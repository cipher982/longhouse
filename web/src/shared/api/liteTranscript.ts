/**
 * The transcript read (`POST .../transcript`, server `lite_projection`)
 * carries every event and all conversation text, but sends each tool body as the
 * preview its collapsed row shows, each tool presentation once per answer, and
 * omit fields at their default value. Hydration rebuilds the full event shape
 * here, at the fetch boundary, so the rest of the app never sees the wire form.
 *
 * An event whose tool input or output was cut keeps a `lite_body` handle; the
 * expanded row fetches the full body with it (`features/session/liteBodies.ts`).
 */
import type {
  AgentEvent,
  AgentSessionProjectionItem,
  AgentToolPresentation,
} from "./agents";
import type { TranscriptAnswer } from "@/shared/transcript/window";

type WireEvent = Partial<AgentEvent> & {
  id: AgentEvent["id"];
  role: string;
  tool_presentation_ref?: string;
  tool_presentation_input?: "same" | { value: unknown };
  tool_presentation_shell_summary?: AgentToolPresentation["shell_summary"];
  tool_presentation_children?: AgentToolPresentation["children"];
};

type Presentations = Record<string, Omit<AgentToolPresentation, "tool_input_json" | "shell_summary" | "children">>;

function hydrateEvent(
  wire: WireEvent,
  { timestamp, sessionId, presentations }: { timestamp: string; sessionId: string; presentations: Presentations | undefined },
): AgentEvent {
  const {
    tool_presentation_ref: ref,
    tool_presentation_input: presentedInput,
    tool_presentation_shell_summary: shellSummary,
    tool_presentation_children: children,
    ...fields
  } = wire;
  const base = ref ? presentations?.[ref] : undefined;
  const toolInput = fields.tool_input_json ?? null;
  const presentation: AgentToolPresentation | null = base
    ? ({
        ...base,
        tool_input_json:
          presentedInput === "same" ? toolInput : presentedInput && typeof presentedInput === "object" ? presentedInput.value : null,
        shell_summary: shellSummary ?? null,
        children: children ?? [],
      } as AgentToolPresentation)
    : null;
  const cut = Boolean(fields.tool_input_truncated || fields.tool_output_truncated);
  return {
    content_text: null,
    interaction_kind: null,
    raw_content_text: null,
    input_origin: null,
    turn_end: null,
    tool_name: null,
    tool_output_text: null,
    tool_call_id: null,
    tool_call_state: null,
    tool_intent: null,
    tool_intent_source: null,
    tool_target: null,
    message_phase: null,
    reasoning_withheld: false,
    task_notification: null,
    waiting_background_agents: null,
    api_error: null,
    in_active_context: true,
    branch_id: null,
    is_head_branch: true,
    event_origin: "durable",
    provisional_state: null,
    provisional_cursor: null,
    provisional_complete: false,
    reconciled_event_id: null,
    tool_output_truncated: false,
    tool_output_original_chars: null,
    media_refs: [],
    item: null,
    timestamp,
    ...fields,
    tool_input_json: toolInput,
    tool_presentation: presentation,
    ...(cut && fields.cursor ? { lite_body: { session_id: sessionId, cursor: fields.cursor } } : {}),
  } as AgentEvent;
}

/** The answer with every sent row in its full shape. */
export function hydrateTranscriptAnswer(
  answer: TranscriptAnswer & { tool_presentations?: Presentations },
): TranscriptAnswer {
  const { tool_presentations: presentations, ...rest } = answer;
  return {
    ...rest,
    rows: answer.rows.map((row) =>
      "keep" in row ? row : { ...row, item: hydrateItem(row.item, answer.session_id, presentations) },
    ),
  };
}

function hydrateItem(
  item: AgentSessionProjectionItem,
  focusSessionId: string,
  presentations: Presentations | undefined,
): AgentSessionProjectionItem {
  const sessionId = item.session_id ?? focusSessionId;
  return {
    action: null,
    continued_from_session_id: null,
    continuation_kind: null,
    origin_label: null,
    parent_origin_label: null,
    parent_continuation_kind: null,
    branched_from_event_id: null,
    ...item,
    session_id: sessionId,
    event: item.event
      ? hydrateEvent(item.event as WireEvent, { timestamp: item.timestamp, sessionId, presentations })
      : (item.event ?? null),
  };
}
