import type { ReactNode } from "react";
import { formatActivitySummary, type WorkStretch } from "@/shared/session/model";
import { RowHead } from "./RowHead";
import { WorkWindow } from "./WorkWindow";

const plural = (count: number, noun: string) => `${count} ${noun}${count === 1 ? "" : "s"}`;

/** One stretch of work: one line that counts up in place, opened on click. */
export function WorkRow({
  stretch,
  rowId,
  expanded,
  onToggle,
  failurePreview,
  tail = false,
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
  children: ReactNode;
}) {
  const { calls, thoughts, running } = stretch;
  const failed = stretch.failed.length + stretch.failedTasks;
  const summary = calls.length > 0 ? formatActivitySummary([...calls]) : "";
  return (
    <div
      id={rowId}
      data-testid="session-work-row"
      data-row-kind="work"
      data-action-count={calls.length}
      className={`tl-noise tl-work${expanded ? " is-expanded" : ""}`}
    >
      <RowHead className="tl-noise__head" onActivate={onToggle} aria-expanded={expanded} aria-controls={`${rowId}-list`}>
        <span className="tl-work__count">
          {calls.length > 0
            ? plural(calls.length, "action")
            : thoughts > 0
              ? plural(thoughts, "thought")
              : stretch.taskNotices > 0
                ? plural(stretch.taskNotices, "background update")
                : plural(stretch.items.length, "item")}
        </span>
        {failed > 0 ? <span className="tl-work__failed">{failed} failed</span> : null}
        {running.length > 0 ? <span className="tl-work__running">{running.length} running</span> : null}
        <span className="tl-noise__summary tl-work__summary">{expanded ? "" : summary}</span>
        <span className={`tl-noise__chev${expanded ? " is-open" : ""}`} aria-hidden="true">›</span>
      </RowHead>
      {failurePreview && !expanded ? (
        <pre className="tl-work__failure" role="note" data-testid="work-failure">{failurePreview}</pre>
      ) : tail && !expanded ? (
        <WorkWindow stretch={stretch} onOpen={onToggle} controls={`${rowId}-list`} />
      ) : null}
      {expanded ? (
        <div className="tl-noise__list tl-work__list" id={`${rowId}-list`}>
          {children}
        </div>
      ) : null}
    </div>
  );
}
