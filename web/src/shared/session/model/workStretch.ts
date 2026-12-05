/**
 * Work stretches: everything the agent did between two messages is one row, so
 * the transcript reads as the conversation. The row stands from the first call
 * and counts up in place; it never appears or disappears around the reader.
 * Questions and approvals are the user's turn, never work. Text the agent
 * writes while it works is work too (agentUpdates); its reply is a message.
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
  /** Text the agent wrote while it worked (see FoldOptions.isUpdate). */
  updates: number;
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
  /**
   * Agent text that belongs to the work: an update between calls, or the
   * newest text while the agent still works. The reply that ends a turn is
   * not; the caller decides, because only it knows whether work goes on.
   */
  isUpdate?: (item: TimelineItem, index: number) => boolean;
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
        updates: run.filter((item) => item.kind === "message").length,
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
      (item.kind === "message" && Boolean(options.isUpdate?.(item, index))) ||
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

const isUserTurn = (item: TimelineItem) =>
  (item.kind === "message" && item.event.role === "user") || (item.kind === "tool" && isHumanInteraction(item.interaction));

/**
 * Indexes of the agent's messages that are updates, not replies: text the
 * provider marks as commentary, text followed in the same turn by a call or a
 * thought, and, while the agent still works, the text after its last call
 * when the turn has work (it may be the reply; it becomes one when the work
 * stops). A provider's
 * final answer is always a reply, and so is text `kept` says was already drawn
 * as a message: a message never leaves the page for the work row.
 */
export function agentUpdates(
  items: readonly TimelineItem[],
  { working, kept }: { working: boolean; kept?: (item: TimelineItem) => boolean },
): Set<number> {
  const updates = new Set<number>();
  // Text after the last call joins work already in its turn, never a row of its own.
  const workBefore: boolean[] = [];
  let seenWork = false;
  const reply = (item: TimelineItem) =>
    item.kind === "message" &&
    item.event.role === "assistant" &&
    (item.event.message_phase === "final_answer" || Boolean(kept?.(item)));
  items.forEach((item, index) => {
    if (isUserTurn(item) || reply(item)) seenWork = false;
    else if (isCall(item) || item.kind === "reasoning") seenWork = true;
    workBefore[index] = seenWork;
  });
  let workAfter = false;
  let lastTurn = true;
  for (let index = items.length - 1; index >= 0; index--) {
    const item = items[index];
    if (isUserTurn(item)) {
      workAfter = false;
      lastTurn = false;
    } else if (isCall(item) || item.kind === "reasoning") {
      workAfter = true;
    } else if (item.kind === "message" && item.event.role === "assistant") {
      const phase = item.event.message_phase;
      const update =
        phase === "commentary" || (phase !== "final_answer" && (workAfter || (lastTurn && working && workBefore[index])));
      if (update && !kept?.(item)) updates.add(index);
    }
  }
  return updates;
}
