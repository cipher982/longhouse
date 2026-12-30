/**
 * A transcript pinned to its bottom never pushes text the reader has seen back
 * down. An update can: the last rows get shorter (a work window closes), or a
 * row under a streaming reply moves above it (a sent message, once its saved
 * row is read). The page then holds the difference as empty space above the
 * live line, and rows that arrive below fill it.
 */
const TAIL_ROWS = 12;
/**
 * The most of the view the space may take. Past it the rows move instead: a
 * jump can be read through, and a blank page cannot (2026-12-29: 965 px held in
 * a 963 px view left no row on screen, and each later move added to it).
 */
const MOST_OF_VIEW = 1 / 3;
export const mostHeld = (view: number) => view * MOST_OF_VIEW;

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
 * The rows that kept their order through an update: the longest run of them
 * still in sequence. The others moved past these on their own, so where they
 * stand now is their place, not a push. On a tie the rows that stood higher
 * stayed, as when a sent message at the end goes in above the reply.
 */
function rowsThatStayed(before: TailLayout, after: TailLayout): Array<[was: number, now: number]> {
  const rows = [...before.tops]
    .flatMap(([row, top]): Array<[number, number]> => {
      const now = after.tops.get(row);
      return now === undefined ? [] : [[top, now]];
    })
    .sort((a, b) => a[0] - b[0]);
  // runs[i]: the longest run that ends at row i.
  const runs: Array<Array<[number, number]>> = [];
  let longest: Array<[number, number]> = [];
  rows.forEach((row, i) => {
    let run: Array<[number, number]> = [];
    for (let j = 0; j < i; j++) if (rows[j][1] <= row[1] && runs[j].length > run.length) run = runs[j];
    runs.push([...run, row]);
    if (runs[i].length > longest.length) longest = runs[i];
  });
  return longest;
}

/**
 * The space to hold after an update, so that no row drawn before it stands
 * lower on screen. Space starts for a row that something moved above, and for
 * `freed`, what the caller holds for; nothing else that gets shorter starts it
 * (a send cancelled, a plan closed). Once there is some, any drop is held. A
 * reader away from the bottom has their own place kept, so space is then only
 * used up. `view` is the height of the scroller, and space never fills it:
 * `reserved` is what something else already keeps empty of it.
 */
export function heldSpace(before: TailLayout, after: TailLayout, { pinned, view, freed = 0, reserved = 0 }: { pinned: boolean; view: number; freed?: number; reserved?: number }): number {
  const grown = after.bottom - before.bottom;
  let dropped = 0;
  let overtaken = 0;
  for (const [top, now] of rowsThatStayed(before, after)) {
    dropped = Math.max(dropped, now - top - grown + before.held);
    overtaken = Math.max(overtaken, now - top);
  }
  const most = !pinned ? before.held : before.held > 0 ? Infinity : freed + overtaken;
  const space = Math.min(dropped, most, mostHeld(view) - reserved);
  return space < 0.5 ? 0 : space;
}
