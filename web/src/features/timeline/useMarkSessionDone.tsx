import { useCallback, useRef } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { ApiError } from "@/shared/api/base";
import { toast } from "react-hot-toast";
import {
  setSessionDone,
  type AgentSessionWorkspaceResponse,
  type TimelineSessionsListResponse,
} from "@/shared/api/agents";

function patchSessionDoneInLists(
  queryClient: ReturnType<typeof useQueryClient>,
  sessionId: string,
  done: boolean,
  doneAt: string | null,
  version?: string | null,
): void {
  queryClient.setQueriesData<TimelineSessionsListResponse>(
    { queryKey: ["agent-sessions"] },
    (current) => {
      if (!current) return current;
      let changed = false;
      const sessions = current.sessions.map((card) => {
        if (card.head.id !== sessionId) return card;
        changed = true;
        return {
          ...card,
          head: {
            ...card.head,
            preference_version: version,
            session_state: {
              ...card.head.session_state,
              working_set: done ? ("history" as const) : ("open" as const),
              unread: done ? false : card.head.session_state.unread,
              done_at: doneAt,
            },
          },
        };
      });
      return changed ? { ...current, sessions } : current;
    },
  );
  queryClient.setQueriesData<AgentSessionWorkspaceResponse>(
    { queryKey: ["agent-session-workspace", sessionId] },
    (current) => {
      if (!current) return current;
      return {
        ...current,
        session: {
          ...current.session,
          preference_version: version,
          session_state: {
            ...current.session.session_state,
            working_set: done ? ("history" as const) : ("open" as const),
            unread: done ? false : current.session.session_state.unread,
            done_at: doneAt,
          },
        },
      };
    },
  );
}

export function useMarkSessionDone() {
  const queryClient = useQueryClient();
  const pendingRef = useRef<Set<string>>(new Set());

  const reopenSession = useCallback(
    async (sessionId: string, version?: string | null) => {
      if (pendingRef.current.has(sessionId)) return false;
      pendingRef.current.add(sessionId);
      try {
        const response = await setSessionDone(sessionId, false, null, version);
        patchSessionDoneInLists(queryClient, sessionId, false, null, response?.preference_version);
        void queryClient.invalidateQueries({ queryKey: ["agent-sessions"] });
        void queryClient.invalidateQueries({ queryKey: ["agent-session-workspace", sessionId] });
        toast.success("Moved back to Open");
        return true;
      } catch {
        void queryClient.invalidateQueries({ queryKey: ["agent-sessions"] });
        void queryClient.invalidateQueries({ queryKey: ["agent-session-workspace", sessionId] });
        toast.error("Failed to reopen session");
        return false;
      } finally {
        pendingRef.current.delete(sessionId);
      }
    },
    [queryClient],
  );

  const markDone = useCallback(
    async (
      sessionId: string,
      doneThrough?: string | null,
      options?: {
        version?: string | null;
        // Runs when the person clicks Undo, alongside the reopen. A caller
        // that navigated away on Done uses it to bring the session back.
        onUndo?: () => void;
      },
    ) => {
      if (pendingRef.current.has(sessionId)) return false;
      pendingRef.current.add(sessionId);
      try {
        const response = await setSessionDone(sessionId, true, doneThrough, options?.version);
        patchSessionDoneInLists(queryClient, sessionId, true, response?.done_at ?? doneThrough ?? null, response?.preference_version);
        void queryClient.invalidateQueries({ queryKey: ["agent-sessions"] });
        void queryClient.invalidateQueries({ queryKey: ["agent-session-workspace", sessionId] });
        toast(
          (t) => (
            <span className="toast-action">
              <span>Moved to History</span>
              <button
                type="button"
                className="toast-action__btn"
                onClick={async (event) => {
                  event.stopPropagation();
                  toast.dismiss(t.id);
                  if (await reopenSession(sessionId, response?.preference_version)) options?.onUndo?.();
                }}
              >
                Undo
              </button>
            </span>
          ),
          { duration: 5000 },
        );
        return true;
      } catch (error) {
        void queryClient.invalidateQueries({ queryKey: ["agent-sessions"] });
        void queryClient.invalidateQueries({ queryKey: ["agent-session-workspace", sessionId] });
        toast.error(error instanceof ApiError && error.status < 500 ? error.message : "Couldn’t confirm the move to History. Check the session and try again.");
        return false;
      } finally {
        pendingRef.current.delete(sessionId);
      }
    },
    [queryClient, reopenSession],
  );

  return { markDone, reopenSession };
}
