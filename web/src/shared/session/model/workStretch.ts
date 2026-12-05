/**
 * Work stretches: everything the agent did between two messages is one row, so
 * the transcript reads as the conversation. The row stands from the first call
 * or thought and counts up in place; it never appears or disappears around the
 * reader. Questions, approvals, and every assistant message (commentary or
 * final) are conversation, never folded work.
 */
import {
  isHumanInteraction,
  isToolInteractionFailed,
  isToolInteractionRunning,
  timelineItemIdentity,
} from "./timelineModel";
import type { TimelineItem, ToolInteraction } from "./types";

export interface WorkStretch {
  key: string;
  items: TimelineItem[];
  calls: ToolInteraction[];
  /** Nothing but thoughts so far. */
  thoughts: number;
  failed: ToolInteraction[];
  running: ToolInteraction[];
  /** Background tasks that reported failing inside it. */
  failedTasks: number;
}

export type FoldedItem =
  | { kind: "item"; item: TimelineItem; index: number }
  | { kind: "work"; stretch: WorkStretch; index: number };

export interface FoldOptions {
  /** System rows that say nothing to the reader fold in when they sit inside work. */
  isMechanical?: (item: TimelineItem, index: number) => boolean;
}

/** A background task reporting in. One that arrives on its own starts a turn, so only work already under way takes it in. */
const isTaskNotice = (item: TimelineItem) =>
  item.kind === "provider_notification" && Boolean(item.event.task_notification);

const isCall = (item: TimelineItem) =>
  (item.kind === "tool" && !isHumanInteraction(item.interaction)) || item.kind === "activity_group";

export function stretchCalls(items: readonly TimelineItem[]): ToolInteraction[] {
  return items.flatMap((item) =>
    item.kind === "tool" ? [item.interaction] : item.kind === "activity_group" ? item.group.interactions : [],
  );
}

export function foldWork(items: readonly TimelineItem[], options: FoldOptions = {}): FoldedItem[] {
  const out: FoldedItem[] = [];
  let run: TimelineItem[] = [];
  let start = 0;
  // Keyed on what it follows: its own first row changes when rows commit out of order.
  let after = "start";

  const flush = () => {
    if (run.length === 0) return;
    const calls = stretchCalls(run);
    out.push({
      kind: "work",
      index: start,
      stretch: {
        key: `work:${after}`,
        items: run,
        calls,
        thoughts: run.filter((item) => item.kind === "reasoning").length,
        failed: calls.filter(isToolInteractionFailed),
        running: calls.filter(isToolInteractionRunning),
        failedTasks: run
          .flatMap((item) => (item.kind === "provider_notification" ? (item.stream ?? [item.event]) : []))
          .filter((event) => event.task_notification?.status === "failed").length,
      },
    });
    run = [];
  };

  items.forEach((item, index) => {
    const folds =
      isCall(item) ||
      item.kind === "reasoning" ||
      (run.length > 0 && (isTaskNotice(item) || options.isMechanical?.(item, index)));
    if (folds) {
      if (run.length === 0) start = index;
      run.push(item);
      return;
    }
    flush();
    out.push({ kind: "item", item, index });
    after = timelineItemIdentity(item);
  });
  flush();
  return out;
}
