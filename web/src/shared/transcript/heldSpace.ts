/**
 * A transcript pinned to its bottom never pushes text the reader has seen back
 * down. An update can: the last rows get shorter (a work window closes), or a
 * row under a streaming reply moves above it (a sent message, once its saved
 * row is read). The page then holds the difference as empty space above the
 * live line, and rows that arrive below fill it.
 */
const TAIL_ROWS = 12;

export interface TailLayout {
  /** The last rows above the live line, by element, and how far down the content each one starts. */
  tops: Map<Element, number>;
  /** Where the content ends, without the space held. */
  bottom: number;
  held: number;
}

/** `line` closes the rows, and only rows sent while the agent worked stand below it. */
export function tailLayout(rows: HTMLElement, line: HTMLElement | null, held: number): TailLayout {
  const tops = new Map<Element, number>();
  let row = (line ? line.previousElementSibling : rows.lastElementChild) as HTMLElement | null;
  for (; row && tops.size < TAIL_ROWS; row = row.previousElementSibling as HTMLElement | null) tops.set(row, row.offsetTop);
  const last = rows.lastElementChild as HTMLElement | null;
  const margin = parseFloat(line?.style.marginTop ?? "") || 0;
  // The last row's own margin is part of the page: a sent message has one, the line has none.
  const below = last ? parseFloat(getComputedStyle(last).marginBottom) || 0 : 0;
  return { tops, bottom: last ? last.offsetTop + last.offsetHeight + below - margin : 0, held };
}

/**
 * The space to hold after an update, so that no row drawn before it stands
 * lower on screen. Space starts for a row that something moved above, and for
 * `freed`, what the caller holds for; nothing else that gets shorter starts it
 * (a send cancelled, a plan closed). Once there is some, any drop is held. A
 * reader away from the bottom has their own place kept, so space is then only
 * used up.
 */
export function heldSpace(before: TailLayout, after: TailLayout, { pinned, freed = 0 }: { pinned: boolean; freed?: number }): number {
  const grown = after.bottom - before.bottom;
  let dropped = 0;
  let overtaken = 0;
  for (const [row, top] of before.tops) {
    const now = after.tops.get(row);
    if (now === undefined) continue;
    dropped = Math.max(dropped, now - top - grown + before.held);
    overtaken = Math.max(overtaken, now - top);
  }
  const most = !pinned ? before.held : before.held > 0 ? Infinity : freed + overtaken;
  const space = Math.min(dropped, most);
  return space < 0.5 ? 0 : space;
}
