import {
  RECEIPT_MARK_LABEL,
  RECEIPT_MARK_SHAPES,
  type ReceiptMarkKind,
} from "@/shared/session/receiptMark";

/**
 * How far a send got, drawn as a static glyph (shapes shared with the phone's
 * transcript): a clock while only this device has it, one tick once Longhouse
 * saved it, two once the agent holds it, and an alert when it did not arrive.
 * The glyph has no text of its own (the label is an attribute), so a row's
 * words never change when it does.
 */
export function ReceiptMark({ kind, label }: { kind: ReceiptMarkKind; label?: string }) {
  const name = label ?? RECEIPT_MARK_LABEL[kind];
  const shape = RECEIPT_MARK_SHAPES[kind];
  return (
    <span
      className={`tl-receipt tl-receipt--${kind}`}
      role="img"
      aria-label={name}
      title={name}
      data-testid="session-receipt-mark"
      data-receipt={kind}
    >
      <svg
        width="16"
        height="12"
        viewBox="0 0 16 12"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
        aria-hidden="true"
        focusable="false"
      >
        {shape.circle ? <circle cx="8" cy="6" r="4.6" /> : null}
        {shape.paths.map((d) => (
          <path key={d} d={d} />
        ))}
      </svg>
    </span>
  );
}
