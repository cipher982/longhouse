/**
 * The mark on a message's copy button, shared by the web transcript and the
 * phone's transcript document: two sheets, then a check once it copied.
 */
export type CopyMarkKind = "copy" | "copied";

/** How long the button says "Copied" before it offers to copy again. */
export const COPIED_MS = 1600;

/** Each mark in a 24x24 box, stroked at 1.75 with round caps and joins. */
export const COPY_MARK_PATHS: Record<CopyMarkKind, string[]> = {
  copy: [
    "M11 9h9a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2h-9a2 2 0 0 1-2-2v-9a2 2 0 0 1 2-2z",
    "M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1",
  ],
  copied: ["M20 6 9 17l-5-5"],
};

/** The mark's SVG as markup, for documents rendered from strings. */
export function copyMarkSvg(kind: CopyMarkKind): string {
  const paths = COPY_MARK_PATHS[kind].map((d) => `<path d="${d}"/>`).join("");
  return `<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" focusable="false">${paths}</svg>`;
}
