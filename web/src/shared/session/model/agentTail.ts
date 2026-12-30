/**
 * What an agent at work thinks and does right now, read from the end of its own
 * transcript. The web page and the phone's draw the same.
 */
import type { AgentSessionProjectionItem } from "@/shared/api/agents";
import { backgroundRunningCalls, callText, type CallText } from "./liveStep";
import { stripLegacyReasoningPrefix, thoughtProse } from "./thoughtProse";
import {
  buildTimelineModel,
  getInteractionDisplayInfo,
  getToolDuration,
  getToolInputRecord,
  getToolTargetText,
  isBareWithheldReasoning,
  isToolInteractionFailed,
  isToolInteractionRunning,
  timelineItemIdentity,
} from "./timelineModel";
import type { TimelineItem, ToolInteraction } from "./types";
import { stretchCalls } from "./workStretch";

/** Raw thinking longer than this shows its last sentences: where it is going. */
const LONG_THOUGHT = 400;
const TAIL_CHARS = 240;

/** Calls a tail keeps: as many as fit under a thought, and some to slide out. */
const CALLS_KEPT = 6;

export interface Said {
  key: string;
  /** A thought is the model to itself (dim, italic); a report is what it answered. */
  kind: "thought" | "report";
  /** The bold title some models open a thought with. */
  title: string | null;
  text: string;
}

const sentences = (text: string) => text.split(/(?<=[.!?])\s+(?=[A-Z"“([])/).map((s) => s.trim()).filter(Boolean);

/** A thought as the window shows it: a title if it opens with one, and its newest sentences. */
export function saidOf(item: TimelineItem): Said | null {
  if (item.kind !== "reasoning") return null;
  if (isBareWithheldReasoning(item.event)) return null;
  let raw = stripLegacyReasoningPrefix(item.event.content_text || "").trim();
  let title: string | null = null;
  const heading = raw.match(/^\*\*([^*\n]{3,80})\*\*\s*/);
  if (heading) {
    title = heading[1].trim();
    raw = raw.slice(heading[0].length);
  }
  let text = thoughtProse(raw).replace(/\s+/g, " ").trim();
  if (text.length > LONG_THOUGHT) {
    const all = sentences(text);
    let tail = "";
    for (let i = all.length - 1; i >= 0 && tail.length + all[i].length < TAIL_CHARS; i--) tail = tail ? `${all[i]} ${tail}` : all[i];
    text = tail || `…${text.slice(-(TAIL_CHARS - 1)).replace(/^\S*\s+/, "")}`;
  }
  if (!text && !title) return null;
  return { key: timelineItemIdentity(item), kind: "thought", title, text };
}

export interface Call {
  key: string;
  icon: string;
  color: string;
  line: CallText;
  /** The whole command or path, on hover. */
  target: string | undefined;
  tone: "ok" | "running" | "failed";
  /** How it ended, or that it did not: "0.6s", "failed 58s", "still running". */
  outcome: string | null;
}

export function callOf(interaction: ToolInteraction, inBackground: boolean): Call {
  const info = getInteractionDisplayInfo(interaction);
  const line = callText(interaction);
  const isRunning = inBackground || isToolInteractionRunning(interaction);
  const isFailed = !isRunning && isToolInteractionFailed(interaction);
  const duration = getToolDuration(interaction.callEvent, interaction.resultEvent);
  return {
    key: `call:${interaction.key}`,
    // `$` belongs to a command; prose never follows it.
    icon: line.command === null && info.icon === "$" ? "" : info.icon,
    color: info.color,
    line,
    target: getToolTargetText(interaction) ?? undefined,
    tone: isRunning ? "running" : isFailed ? "failed" : "ok",
    outcome: isRunning ? "still running" : isFailed ? ["failed", duration].filter(Boolean).join(" ") : duration || null,
  };
}

export interface TailCall extends Call {
  startedMs: number;
}

export interface AgentTail {
  /** Its newest thought; where the provider withholds those, what it last wrote. */
  said: Said | null;
  /** Its newest calls, oldest first, those still running last. */
  calls: TailCall[];
  /** What it answered its parent. */
  report: Said | null;
}

export const NO_TAIL: AgentTail = { said: null, calls: [], report: null };

function newest<T, R>(list: readonly T[], read: (entry: T) => R | null): R | null {
  for (let index = list.length - 1; index >= 0; index -= 1) {
    const found = read(list[index]);
    if (found !== null) return found;
  }
  return null;
}

/** An item the agent wrote for a reader, as `kind`. */
function wroteAs(kind: Said["kind"]) {
  return (item: TimelineItem): Said | null => {
    const text = item.kind === "message" && item.event.role === "assistant" ? thoughtProse(item.event.content_text ?? "") : "";
    return text ? { key: `${kind}:${timelineItemIdentity(item)}`, kind, title: null, text } : null;
  };
}

/**
 * An Antigravity agent answers with a `send_message` call and then writes that
 * it did; every other agent's last message is its answer.
 */
function reportOf(items: readonly TimelineItem[]): Said | null {
  for (let index = items.length - 1; index >= 0; index -= 1) {
    const item = items[index];
    const sent = newest(stretchCalls([item]), (call) => (call.toolName === "send_message" ? call : null));
    const message = getToolInputRecord(sent?.callEvent?.tool_input_json)?.Message;
    if (sent && typeof message === "string" && message.trim()) {
      return { key: `report:${sent.key}`, kind: "report", title: null, text: thoughtProse(message) };
    }
    // Only its closing words may follow the answer.
    if (item.kind === "provider_notification" || (item.kind === "message" && item.event.role === "user")) break;
  }
  return newest(items, wroteAs("report"));
}

/** From the newest rows of its transcript. */
export function agentTailOf(rows: AgentSessionProjectionItem[]): AgentTail {
  const { items } = buildTimelineModel(rows);
  if (items.length === 0) return NO_TAIL;
  const background = backgroundRunningCalls(items, undefined);
  const calls = stretchCalls(items)
    .slice(-CALLS_KEPT)
    .map((interaction): TailCall => {
      const call = callOf(interaction, background.has(interaction.key));
      // Beside other agents' calls a line says what it is for, and the command is on hover.
      const line = call.line.command && call.line.text ? { ...call.line, command: null } : call.line;
      return { ...call, line, icon: line === call.line ? call.icon : "", startedMs: Date.parse(interaction.timestamp) };
    });
  return {
    said: newest(items, saidOf) ?? newest(items, wroteAs("thought")),
    calls: [...calls.filter((call) => call.tone !== "running"), ...calls.filter((call) => call.tone === "running")],
    report: reportOf(items),
  };
}
