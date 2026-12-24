import { localDeadlineMs } from "@/shared/lib/dateUtils";
/**
 * The one client reading of the server's status vocabulary.
 *
 * The server authors every status word (the primary ladder in `state_projector.rs`,
`assemble_presentation`, and `schemas/session_state_contract.yml`:
 * "Thinking", "Using Bash", "Needs your answer", "Waiting on 1 background agent",
 * ...). A client shows `presentation.primary.label` verbatim and adds only a
 * duration. The one thing the client decides for itself is freshness: a work
 * claim whose `valid_until` has passed on the reader's clock is no longer
 * allowed to speak, so a cached snapshot can never keep saying "Using Bash".
 *
 * The session header, the composer, the runtime strip, the Hearth and the
 * live-status lab all read status through these functions.
 *
 * Do not repair badge state in a client (for example by scanning the loaded
 * transcript tail): that is a second state machine with pagination and ordering
 * bugs. The same reader-clock rules live in iOS `SessionStateFacts.ledgerEvidence`;
 * a change to one is a change to both: the activity verdict has no transport
 * term (a connecting or disconnected viewer socket belongs on the connection
 * line), unknown renders quiet, and an expired window is reconciled by a refetch.
 */
import type { SessionStateFacts } from "@/shared/api/agents";
import type { ActivityEvidence } from "./activityEvidence";

/** What an expired work claim reads as. Never idle, never ended: unknown. */
export const ACTIVITY_UNCERTAIN_LABEL = "Activity uncertain";

/** The served attention axis (`presentation.signal.state`). */
export type SessionSignal = "attention" | "working" | "quiet" | "unknown" | "closed";

type StatusFacts = Pick<SessionStateFacts, "presentation"> & Partial<Pick<SessionStateFacts, "working_set">>;

function signalWindowPassed(facts: StatusFacts, nowMs: number): boolean {
  const { signal, primary } = facts.presentation;
  if (!signal) return true;
  // Durable questions, terminal states and idle have no deadline. Live
  // work (including quiet background work) always needs a valid one.
  if (signal.valid_until == null) {
    if (signal.state === "quiet" && facts.working_set === "history") return false;
    return signal.state === "working" || primary?.key === "delegated_work" || primary?.key === "stalled";
  }
  return !(nowMs < localDeadlineMs(signal.valid_until));
}

/**
 * The freshness gate: has the served claim outlived its window on this clock?
 * A snapshot without the signal (a cached frame from before the field existed)
 * carries no valid claim, so it reads as expired, matching `servedSignal`'s unknown.
 */
export function workClaimExpired(facts: StatusFacts, nowMs: number): boolean {
  const signal = facts.presentation.signal;
  if (!signal) return true;
  return signalWindowPassed(facts, nowMs);
}


/**
 * The server's attention axis, with the one thing the client decides itself:
 * a claim whose `valid_until` has passed reads as unknown until a new frame
 * lands. A snapshot without the field is unknown, never quiet.
 */
export function servedSignal(facts: StatusFacts, nowMs: number): SessionSignal {
  const signal = facts.presentation.signal;
  if (!signal) return "unknown";
  return signalWindowPassed(facts, nowMs) ? "unknown" : signal.state;
}

/** Is the session working, on evidence that is still valid? */
export function sessionIsWorking(facts: StatusFacts, nowMs: number): boolean {
  return servedSignal(facts, nowMs) === "working";
}

/** Does the current Runtime Host presentation carry a broad attention signal? */
export function sessionNeedsInteraction(facts: StatusFacts, nowMs: number): boolean {
  return servedSignal(facts, nowMs) === "attention";
}

/**
 * The delegated-work sentence ("Waiting on 1 background agent"), or null.
 * The tool field belongs to the main loop, so the client must never re-derive
 * this from `activity`; the delegation claim has its own freshness window.
 */
export function delegatedWorkLabel(facts: StatusFacts, nowMs: number): string | null {
  const primary = facts.presentation.primary;
  return primary?.key === "delegated_work" &&
    primary.label &&
    !workClaimExpired(facts, nowMs)
    ? primary.label
    : null;
}

/**
 * Is the headline the last report of background work ("Last observed: 2
 * commands running")? The server serves it as `no_recent_activity` stamped with
 * the report's own time, while the delegation axis is unknown with the report
 * still in it. The BACKGROUND line already shows that report and its age.
 */
export function headlineIsLastObservedBackground(
  facts: Pick<SessionStateFacts, "presentation" | "delegation">,
): boolean {
  const primary = facts.presentation.primary;
  const delegation = facts.delegation;
  if (primary?.key !== "no_recent_activity" || delegation?.state !== "unknown" || !((delegation.count ?? 0) > 0)) {
    return false;
  }
  const headlineAt = Date.parse(primary.observed_at ?? "");
  return Number.isFinite(headlineAt) && headlineAt === Date.parse(delegation.observed_at ?? "");
}

/**
 * The words for a pending interaction: always the server's own copy. It tells
 * a question ("Needs your answer") from an approval ("Needs approval"); a client
 * that invents "Waiting for approval" makes a question read as something else.
 */
export function pendingInteractionLabel(facts: Pick<SessionStateFacts, "presentation"> & Partial<Pick<SessionStateFacts, "working_set">>): string {
  return facts.presentation.primary?.label?.trim() || "Needs attention";
}

/** The label for a working session: the served label, verbatim. */
export function workingStatusLabel(facts: Pick<SessionStateFacts, "presentation"> & Partial<Pick<SessionStateFacts, "working_set">>): string {
  return facts.presentation.primary?.label?.trim() || "Working";
}

/**
 * The main loop's own working label, without the background work the server
 * appends ("Thinking", not "Thinking · 3 subagents"), for a surface that
 * shows background work on a line of its own.
 */
export function mainLoopStatusLabel(facts: Pick<SessionStateFacts, "presentation"> & Partial<Pick<SessionStateFacts, "working_set">>): string {
  return facts.presentation.primary?.main_label?.trim() || workingStatusLabel(facts);
}

/**
 * The tool a session is running right now, or null. A finished tool leaves
 * its name on the activity fact, so only `executing` may claim one.
 */
export function executingToolName(activity: (ActivityEvidence & { tool?: string | null }) | null | undefined): string | null {
  if (activity?.state !== "executing") return null;
  return activity.tool?.trim() || null;
}
