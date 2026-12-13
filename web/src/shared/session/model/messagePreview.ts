// Protect the renderer from extreme pastes without cutting ordinary replies.
const MAX_BYTES = 1024 * 1024;

export function messagePreview(text: string): string {
  // UTF-8 needs at most three bytes per UTF-16 code unit.
  if (text.length * 3 <= MAX_BYTES) return text;
  if (text.length <= MAX_BYTES && new TextEncoder().encode(text).length <= MAX_BYTES) return text;

  // Bound both dense line dumps and single-line payloads. Keep a continuous prefix.
  const prefix = text.slice(0, 16_384).split("\n", 220).join("\n");
  return prefix.replace(/[\uD800-\uDBFF]$/, "");
}
