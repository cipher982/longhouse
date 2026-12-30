/** Follows the end of a subagent's own transcript, for its parent's page to draw. */
import { useEffect, useMemo, useRef } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { followTranscript, transcriptQuery, type TranscriptFollower } from "@/shared/transcript/sync";
import { useDocumentVisible } from "@/shared/hooks/useDocumentVisible";
import { agentTailOf, NO_TAIL, type AgentTail } from "@/shared/session/model/agentTail";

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
  return useMemo(() => (rows ? agentTailOf(rows.map((row) => row.item)) : NO_TAIL), [rows]);
}
