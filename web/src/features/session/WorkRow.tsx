import { useEffect, useState, type ReactNode } from "react";
import {
  formatActivitySummary,
  getInteractionDisplayInfo,
  getToolIntentLabel,
  getToolSummary,
  isEditInteraction,
  isToolIntentAuthored,
  type ToolInteraction,
  type WorkStretch,
} from "@/shared/session/model";
import { LaunchedAgents } from "./SubagentRows";
import { WorkWindow } from "./WorkWindow";

const NO_CALLS: ReadonlySet<string> = new Set();

const plural = (count: number, noun: string) => `${count} ${noun}${count === 1 ? "" : "s"}`;

/** Generic one-call category labels ("Ran 1 command", "Read 1 file") that say less than the call itself. */
const GENERIC_SINGLE_SUMMARY_RE =
  /^(?:Ran 1 command|Read 1 file|Searched 1 time|Listed 1 directory|Viewed 1 page|Called 1 call|Edited 1|Waited 1 time)$/;

/**
 * Human-first summary for a single-call work stretch: prefer an edit diff stat,
 * then the agent's authored intent, then a specific shell operation, then the
 * tool's display name + target.
 */
function singleCallSummary(interaction: ToolInteraction): string {
  if (isEditInteraction(interaction)) {
    const editSummary = formatActivitySummary([interaction]);
    if (editSummary && !GENERIC_SINGLE_SUMMARY_RE.test(editSummary)) return editSummary;
  }
  const intent = getToolIntentLabel(interaction);
  if (intent && isToolIntentAuthored(interaction)) return intent;
  const activity = formatActivitySummary([interaction]);
  if (activity && !GENERIC_SINGLE_SUMMARY_RE.test(activity)) return activity;
  const target = getToolSummary(interaction);
  const displayName = getInteractionDisplayInfo(interaction).displayName;
  if (target) return displayName ? `${displayName} ${target}` : target;
  return activity || displayName;
}

/** One stretch of work: one line that counts up in place, opened on click. */
export function WorkRow({
  stretch,
  rowId,
  expanded,
  onToggle,
  failurePreview,
  tail = false,
  earlierCount = 0,
  earlier = null,
  forceShowEarlier = false,
  background = NO_CALLS,
  children,
}: {
  stretch: WorkStretch;
  rowId: string;
  expanded: boolean;
  onToggle: () => void;
  /** Output of the failure the work stopped on. */
  failurePreview?: string | null;
  /** Nothing follows it: closed, it shows its newest lines in a window. */
  tail?: boolean;
  /** Hidden older rows in a long stretch, revealed on demand. */
  earlierCount?: number;
  earlier?: ReactNode;
  /** Reveal hidden earlier rows when a deep link targets one of them. */
  forceShowEarlier?: boolean;
  /** Calls whose command still runs in the background, by key. */
  background?: ReadonlySet<string>;
  children: ReactNode;
}) {
  const [showEarlier, setShowEarlier] = useState(false);
  useEffect(() => {
    if (!expanded) setShowEarlier(false);
  }, [expanded]);
  useEffect(() => {
    if (forceShowEarlier) setShowEarlier(true);
  }, [forceShowEarlier]);

  const { calls, thoughts, visibleThoughts, running } = stretch;
  const runningCount = running.length + calls.filter((call) => background.has(call.key) && !running.includes(call)).length;
  const failed = stretch.failed.length + stretch.failedTasks;
  const isSingleCall = calls.length === 1 && visibleThoughts === 0 && stretch.taskNotices === 0;
  const summary =
    calls.length === 1
      ? singleCallSummary(calls[0])
      : calls.length > 0
        ? formatActivitySummary([...calls])
        : "";
  // A solo completed/running call with a concrete summary ("Edited store.py +16 -0",
  // "Run related timeline tests") leads with what happened instead of stuttering "1 action".
  const omitSoloCount = isSingleCall && !expanded && summary.length > 0;
  return (
    <div
      id={rowId}
      data-testid="session-work-row"
      data-row-kind="work"
      data-action-count={calls.length}
      className={`tl-noise tl-work${expanded ? " is-expanded" : ""}${omitSoloCount ? " is-solo" : ""}`}
    >
      <button
        type="button"
        className="tl-noise__head tl-work__head"
        onClick={onToggle}
        aria-expanded={expanded}
        aria-controls={`${rowId}-list`}
      >
        <span className={`tl-work__chev${expanded ? " is-open" : ""}`} aria-hidden="true">›</span>
        {omitSoloCount ? null : (
          <span className="tl-work__count">
            {calls.length > 0
              ? plural(calls.length, "action")
              : thoughts > 0
                ? plural(thoughts, "thought")
                : stretch.taskNotices > 0
                  ? plural(stretch.taskNotices, "background update")
                  : plural(stretch.items.length, "item")}
          </span>
        )}
        {calls.length > 0 && visibleThoughts > 0 ? (
          <span className="tl-work__thoughts">{plural(visibleThoughts, "thought")}</span>
        ) : null}
        {failed > 0 ? <span className="tl-work__failed">{failed} failed</span> : null}
        {runningCount > 0 ? <span className="tl-work__running">{runningCount} running</span> : null}
        <span className="tl-noise__summary tl-work__summary">{expanded ? "" : summary}</span>
      </button>
      {expanded ? null : <LaunchedAgents agents={calls.flatMap((call) => call.children ?? [])} summary={summary} onShowAll={onToggle} />}
      {failurePreview && !expanded ? (
        <pre className="tl-work__failure" role="note" data-testid="work-failure">{failurePreview}</pre>
      ) : tail && !expanded ? (
        <WorkWindow stretch={stretch} background={background} onOpen={onToggle} controls={`${rowId}-list`} />
      ) : null}
      {expanded ? (
        <div className="tl-noise__list tl-work__list" id={`${rowId}-list`}>
          {earlierCount > 0 && !showEarlier ? (
            <button
              type="button"
              className="tl-noise__earlier tl-work__earlier"
              onClick={() => setShowEarlier(true)}
            >
              Show {earlierCount} earlier
            </button>
          ) : earlier}
          {children}
        </div>
      ) : null}
    </div>
  );
}
