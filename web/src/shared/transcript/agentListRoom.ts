import { mostHeld } from "./heldSpace";

/**
 * The room a list of agents takes at the end of a transcript. It never gives
 * height back by itself: that would drop every line under a reader pinned to
 * the bottom. The tails of agents that are back, then the whole list, go to
 * whatever the transcript adds above, px for px; what is left once the agent
 * rests counts as space the page holds (heldSpace.ts).
 */
export interface ListRoom {
  /** How tall everything else was. */
  above: number;
  height: number;
}

/** The first elbow reaches this far up beside the live line, inside the list's own box. */
export const REACH_PX = 14;

/** What its rows take, whatever height the list keeps. */
function rowsHeight(list: HTMLElement): number {
  const last = list.lastElementChild as HTMLElement | null;
  return last ? last.offsetTop + last.offsetHeight - list.offsetTop : 0;
}

export interface SettledList {
  room: ListRoom;
  /** Agents whose tail has no room left. */
  closed: string[];
  /** Nothing of it is left. */
  isGone: boolean;
}

/**
 * Sizes the list after an update of the page, before it is painted. `was` is
 * its room at the last one, `page` holds the transcript with the list at its
 * end, and `spare` is the space held over the live line, which is not the
 * list's to give. Rows carry `data-key`, a closing one `data-closing`, and its
 * tail `data-tail`. The list must not have been shorter than `was` for even one
 * reading of the layout, or the browser has scrolled the page.
 */
export function settleAgentList(
  list: HTMLElement,
  page: HTMLElement,
  was: ListRoom | null,
  { spare, view, isOver, hasRested }: { spare: number; view: number; isOver: boolean; hasRested: boolean },
): SettledList {
  const above = page.offsetHeight - list.offsetHeight - spare;
  const closed: string[] = [];
  let height = was ? Math.max(0, Math.min(was.height, was.above + was.height - above)) : 0;
  if (isOver) {
    if (hasRested) height = Math.min(height, Math.max(0, mostHeld(view) - spare) + REACH_PX);
  } else {
    let extra = rowsHeight(list) - height;
    for (const tail of was ? list.querySelectorAll<HTMLElement>("[data-closing] [data-tail]") : []) {
      if (extra <= 0) break;
      const full = tail.offsetHeight;
      const left = Math.max(0, full - extra);
      tail.style.height = `${left}px`;
      extra -= full - left;
      if (left > 0) break;
      closed.push(tail.closest<HTMLElement>("[data-key]")!.dataset.key!);
    }
    height = Math.max(height, rowsHeight(list));
  }
  list.style.height = isOver ? `${height}px` : "";
  list.style.minHeight = `${height}px`;
  return { room: { above, height }, closed, isGone: isOver && height <= REACH_PX };
}
