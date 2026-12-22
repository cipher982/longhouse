/**
 * Work stretches: everything the agent did between two messages is one row, so
 * the transcript reads as the conversation. The row stands from the first call
 * or thought and counts up in place; it never appears or disappears around the
 * reader. Questions, approvals, and every assistant message (commentary or
 * final) are conversation, never folded work.
 *
 * Why every assistant message stays out of work: folding commentary
 * (`agentUpdates`, reverted 2026-12-05) hid substantive mid-turn answers written
 * alongside tool calls, diverged from the iOS transcript (stackSteps.ts) and
 * provider terminals, and hid the only readable trace on harnesses that
 * withhold thinking (Claude Code, Codex).
 *
 * Why a stretch is one row: while an agent worked, the page grew a row per call
 * and thought, live rows came and went around the reader, and finding the next
 * message took pages of scrolling. A stretch that is keyed by what precedes it
 * (not by its own first row) survives rows committing out of order. A host that
 * once committed rows it never served made a whole turn vanish, which is why
 * nothing the reader has seen may leave the page before its replacement is drawn.
 * Frontier note: showing live background agents inline under the newest row was
 * tried and reverted 2026-12-03: when that row shrank or left, the scroller
 * clamped and a bottom-pinned reader dropped by its height (76 px). The fix
 * needs the frontier's space held after it shrinks (flex-shrink: 0 on
 * `.timeline-pane__rows`) until later rows fill it. Replay check:
 * `make session-replay` (judges every frame for vanished, doubled or pushed rows).
 */
import {
  isBareWithheldReasoning,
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
  /** All reasoning rows in this stretch (including withheld markers). */
  thoughts: number;
  /** Reasoning rows with readable text (excludes withheld empty blocks). */
  visibleThoughts: number;
  /** Consecutive standalone task notices grouped together (>= 3 in one turn). */
  taskNotices: number;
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
  /** What a stretch is keyed by: the row before it. Defaults to the row's transcript identity. */
  identity?: (item: TimelineItem) => string;
  /**
   * Rows the caller draws between items (a send on its way), by the index of
   * the item they stand before and the key of the last one: work ends there,
   * and the work after them is keyed by it.
   */
  breaks?: ReadonlyMap<number, string>;
}

/** A background task reporting in. One that arrives on its own starts a turn, so only work already under way takes it in. */
const isTaskNotice = (item: TimelineItem) =>
  item.kind === "provider_notification" && Boolean(item.event.task_notification);

/** Single-event standalone task notice eligible for >= 3 consecutive grouping (already-grouped multi-event streams and batched notices stay visible). */
const isStandaloneTaskNotice = (item: TimelineItem) =>
  isTaskNotice(item) &&
  !(item.kind === "provider_notification" && item.stream && item.stream.length > 1) &&
  !(item.kind === "provider_notification" && item.event.task_notification?.additional_items?.length);

const isCall = (item: TimelineItem) =>
  (item.kind === "tool" && !isHumanInteraction(item.interaction)) || item.kind === "activity_group";

export function stretchCalls(items: readonly TimelineItem[]): ToolInteraction[] {
  return items.flatMap((item) =>
    item.kind === "tool" ? [item.interaction] : item.kind === "activity_group" ? item.group.interactions : [],
  );
}

/** Minimum consecutive standalone task notices before folding into a group. */
const STANDALONE_TASK_NOTICE_GROUP_MIN = 3;

function makeStretch(key: string, items: TimelineItem[]): WorkStretch {
  const calls = stretchCalls(items);
  return {
    key,
    items,
    calls,
    thoughts: items.filter((item) => item.kind === "reasoning").length,
    visibleThoughts: items.filter((item) => item.kind === "reasoning" && !isBareWithheldReasoning(item.event)).length,
    taskNotices: items.filter(isTaskNotice).length,
    failed: calls.filter(isToolInteractionFailed),
    running: calls.filter(isToolInteractionRunning),
    failedTasks: items
      .flatMap((item) => (item.kind === "provider_notification" ? (item.stream ?? [item.event]) : []))
      .filter((event) => event.task_notification?.status === "failed").length,
  };
}

/**
 * The stretch without the calls the live line shows, or null when they were all
 * of it. A call joins the row when it returns, so the row holds what is done
 * and no call is drawn twice.
 */
export function stretchWithout(stretch: WorkStretch, live: ReadonlySet<string>): WorkStretch | null {
  if (!stretch.running.some((call) => live.has(call.key))) return stretch;
  const items = stretch.items.filter((item) => item.kind !== "tool" || !live.has(item.interaction.key));
  return items.length > 0 ? makeStretch(stretch.key, items) : null;
}

export function foldWork(items: readonly TimelineItem[], options: FoldOptions = {}): FoldedItem[] {
  const out: FoldedItem[] = [];
  let run: TimelineItem[] = [];
  let start = 0;
  let noticeRun: Array<{ item: TimelineItem; index: number }> = [];
  // Keyed on what it follows: its own first row changes when rows commit out of order.
  const identity = options.identity ?? timelineItemIdentity;
  let after = "start";

  const flushNoticeRun = () => {
    if (noticeRun.length === 0) return;
    if (noticeRun.length >= STANDALONE_TASK_NOTICE_GROUP_MIN) {
      out.push({
        kind: "work",
        index: noticeRun[0].index,
        stretch: makeStretch(
          `work:notices:${after}`,
          noticeRun.map((entry) => entry.item),
        ),
      });
    } else {
      for (const entry of noticeRun) {
        out.push({ kind: "item", item: entry.item, index: entry.index });
      }
    }
    after = identity(noticeRun[noticeRun.length - 1].item);
    noticeRun = [];
  };

  const flush = () => {
    flushNoticeRun();
    if (run.length === 0) return;
    out.push({
      kind: "work",
      index: start,
      stretch: makeStretch(`work:${after}`, run),
    });
    run = [];
  };

  items.forEach((item, index) => {
    const broken = options.breaks?.get(index);
    if (broken !== undefined) {
      flush();
      after = broken;
    }
    if (run.length > 0 && (isCall(item) || item.kind === "reasoning" || isTaskNotice(item) || options.isMechanical?.(item, index))) {
      run.push(item);
      return;
    }
    if (isCall(item) || item.kind === "reasoning") {
      flushNoticeRun();
      if (run.length === 0) start = index;
      run.push(item);
      return;
    }
    if (isStandaloneTaskNotice(item)) {
      // Buffer consecutive standalone single-event task notices: 1-2 stay
      // individual rows; 3+ in the same stretch without a message, waiting row,
      // or multi-event task stream between them fold.
      noticeRun.push({ item, index });
      return;
    }
    flush();
    out.push({ kind: "item", item, index });
    after = identity(item);
  });
  flush();
  return out;
}
