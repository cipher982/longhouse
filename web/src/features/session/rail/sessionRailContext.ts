import { createContext, useContext, useEffect } from "react";
import type { SessionGoal } from "@/shared/api/agents";
import type { StatusLampState } from "@/shared/instruments/StatusLamp";
import type { HearthSnapshot } from "@/shared/instruments/hearth/signals";

/** What the open session tells the rail about itself, so the rail can show
 * it even when it is not among the recent sessions the rail lists. */
export interface RailActiveSession {
  id: string;
  title: string;
  provider: string | null;
  host: string | null;
  stateText: string;
  tone: "live" | "attention" | "unknown" | "cool";
  statusKey?: string | null;
  /** True when the session has an explicit active answer/approval request. */
  needsUser?: boolean;
  /** Canonical failed run/launch state; independent of unread-result wording. */
  failed?: boolean;
  /** The server's tier for the session (`working_set` "open", not closed). */
  open?: boolean;
  /** Active provider goal, if any. */
  goal?: SessionGoal | null;
}

/** One rail row: the session, its Timeline tier, and the Timeline's lamp. */
export type RailRow = RailActiveSession & {
  lamp: StatusLampState;
  group: "open" | "history";
  /** True when an Open Console session carries an unread result. */
  unread?: boolean;
  /** True when the owner can mark this Open Console session Done. */
  canDone?: boolean;
  /** Result timestamp to pass as done_through when marking Done. */
  lastResultAt?: string | null;
  preferenceVersion?: string | null;
  /** The row's fire, from the listed session's own counters; absent for an
   * open session the list does not carry, which keeps the plain dot. */
  hearth?: HearthSnapshot;
  /** The second line under a live or waiting row: the server's status label
   * ("Using Bash", "Needs your answer"). Only the open session adds a
   * duration, from its page's turn clock; a listed row has no turn start, and
   * the activity heartbeat is a different clock that would disagree. */
  detail?: string;
};

export interface SessionRailContextValue {
  reportActiveSession: (session: RailActiveSession | null) => void;
}

export const SessionRailContext = createContext<SessionRailContextValue | null>(null);

/** The open session's page tells the rail what it looks like right now. */
export function useReportActiveSession(session: RailActiveSession | null) {
  const report = useContext(SessionRailContext)?.reportActiveSession;
  useEffect(() => {
    report?.(session);
  }, [report, session]);
}
