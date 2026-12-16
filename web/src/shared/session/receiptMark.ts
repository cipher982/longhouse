/**
 * The static mark under a sent message, shared by the web transcript and the
 * phone's transcript document: a clock while only this device has it, one
 * tick once Longhouse saved it, two once the agent holds it, an alert when it
 * did not arrive. It never animates; the agent's own activity is shown apart.
 */
export type ReceiptMarkKind = "sending" | "saved" | "delivered" | "failed";

/** What each mark says to a screen reader and on hover. */
export const RECEIPT_MARK_LABEL: Record<ReceiptMarkKind, string> = {
  sending: "Sending",
  saved: "Saved by Longhouse",
  delivered: "Delivered",
  failed: "Not delivered",
};

/** Each mark in a 16x12 box, stroked at 1.5 with round caps and joins. */
export const RECEIPT_MARK_SHAPES: Record<ReceiptMarkKind, { circle: boolean; paths: string[] }> = {
  sending: { circle: true, paths: ["M8 3.7V6l1.6 1.1"] },
  saved: { circle: false, paths: ["M4 6.3 6.7 9l5.4-6"] },
  delivered: { circle: false, paths: ["M1.6 6.3 4.3 9l5.4-6", "M7.4 8.3 8.1 9l5.4-6"] },
  failed: { circle: true, paths: ["M8 3.6v2.8", "M8 8.4h.01"] },
};

export function isReceiptMarkKind(value: unknown): value is ReceiptMarkKind {
  return value === "sending" || value === "saved" || value === "delivered" || value === "failed";
}

/** The mark's SVG as markup, for documents rendered from strings. */
export function receiptMarkSvg(kind: ReceiptMarkKind): string {
  const shape = RECEIPT_MARK_SHAPES[kind];
  const circle = shape.circle ? '<circle cx="8" cy="6" r="4.6"/>' : "";
  const paths = shape.paths.map((d) => `<path d="${d}"/>`).join("");
  return `<svg width="16" height="12" viewBox="0 0 16 12" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" focusable="false">${circle}${paths}</svg>`;
}
