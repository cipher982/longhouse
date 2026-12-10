import { useEffect, useRef } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { useDocumentVisible } from "@/shared/hooks/useDocumentVisible";
import { followAllowed, sessionFollower } from "./sessionFollower";

/**
 * Keep the listed sessions' transcripts current in the background, in list
 * order, so switching to one paints its current state (sessionFollower.ts).
 * The open session is left to its page. A hidden tab, Data Saver or a 2G link
 * reads nothing. `hold` keeps following the list registered last (a search
 * showing its results in place of the list).
 */
export function useSessionFollow(
  sessionIds: readonly string[],
  activeSessionId: string | null,
  { hold = false }: { hold?: boolean } = {},
) {
  const queryClient = useQueryClient();
  const documentVisible = useDocumentVisible();
  const token = useRef<symbol>(Symbol("session-follow"));
  const key = sessionIds.join(",");

  useEffect(() => {
    if (hold) return;
    sessionFollower(queryClient).register(token.current, key ? key.split(",") : [], activeSessionId);
  }, [queryClient, key, activeSessionId, hold]);

  useEffect(() => {
    const follower = sessionFollower(queryClient);
    const owned = token.current;
    return () => follower.unregister(owned);
  }, [queryClient]);

  useEffect(() => {
    sessionFollower(queryClient).setRunning(documentVisible && followAllowed());
  }, [queryClient, documentVisible]);
}
