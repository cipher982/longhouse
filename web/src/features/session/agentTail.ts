/**
 * What an agent at work thinks and does right now, read from the end of its own
 * transcript, for its parent's page to draw.
 */
import { useEffect, useMemo, useRef } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { followTranscript, transcriptQuery, type TranscriptFollower } from "@/shared/transcript/sync";
import type { TranscriptRow } from "@/shared/transcript/window";
import { useDocumentVisible } from "@/shared/hooks/useDocumentVisible";
import {
  backgroundRunningCalls,
  buildTimelineModel,
  getToolInputRecord,
  stretchCalls,
  timelineItemIdentity,
  type TimelineItem,
} from "@/shared/session/model";
import { thoughtProse } from "@/shared/session/model/thoughtProse";
import { callOf, saidOf, type Call, type Said } from "./workTicker";

/** Calls a tail keeps: as many as fit under a thought, and some to slide out. */
const CALLS_KEPT = 6;

const readers = new Map<string, Set<() => void>>();

/** The stream says these agents wrote more; `any`, that some may have while nobody listened. */
export function workersWrote(sessionIds: readonly string[] | "any"): void {
  for (const id of sessionIds === "any" ? [...readers.keys()] : sessionIds) {
    for (const read of readers.get(id) ?? []) read();
  }
}

function onWorkerWrote(sessionId: string, read: () => void): () => void {
  const listening = readers.get(sessionId) ?? new Set();
  readers.set(sessionId, listening.add(read));
  return () => {
    listening.delete(read);
    if (listening.size === 0 && readers.get(sessionId) === listening) readers.delete(sessionId);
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

const NOTHING: AgentTail = { said: null, calls: [], report: null };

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

export function agentTailOf(rows: readonly TranscriptRow[]): AgentTail {
  const { items } = buildTimelineModel(rows.map((row) => row.item));
  if (items.length === 0) return NOTHING;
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

/** Follows the end of an agent's transcript while this page is looked at. */
export function useAgentTail(sessionId: string, lastActivityAt: string | null | undefined): AgentTail {
  const queryClient = useQueryClient();
  const isVisible = useDocumentVisible();
  const { data } = useQuery(transcriptQuery(queryClient, sessionId, "tail"));
  const followerRef = useRef<TranscriptFollower | null>(null);
  useEffect(() => {
    if (!isVisible) return;
    const follower = followTranscript(queryClient, sessionId, "tail");
    followerRef.current = follower;
    const stopListening = onWorkerWrote(sessionId, () => follower.changed());
    return () => {
      stopListening();
      follower.stop();
      followerRef.current = null;
    };
  }, [queryClient, sessionId, isVisible]);
  // The subagent list is read on a clock of its own, which covers a wake that
  // never came: an agent not yet linked to its parent has no one to tell.
  useEffect(() => followerRef.current?.changed(), [lastActivityAt, isVisible, sessionId]);
  const rows = data?.rows;
  return useMemo(() => (rows ? agentTailOf(rows) : NOTHING), [rows]);
}
