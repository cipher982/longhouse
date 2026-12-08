/**
 * The pictures a send carried, as this page saw them, keyed by the send's
 * client request id. A send's row shows its images from the moment it is
 * sent: first from the bytes this page holds (object URLs), and once those
 * are gone (after delivery, or a send from another client) from the server's
 * copy of the upload. The transcript echo of the same send reuses the local
 * URLs, so the picture never blanks or reloads at the handoff.
 */

const MAX_SENDS = 12;

/** Insertion-ordered, so the oldest send is evicted first. */
const local = new Map<string, string[]>();

/** Remember the local bytes of a send's images; a no-op once remembered. */
export function rememberSendPreviews(clientRequestId: string | null | undefined, blobs: readonly Blob[]): void {
  if (!clientRequestId || blobs.length === 0 || local.has(clientRequestId)) return;
  local.set(
    clientRequestId,
    blobs.map((blob) => URL.createObjectURL(blob)),
  );
  while (local.size > MAX_SENDS) {
    const oldest = local.keys().next().value as string;
    local.get(oldest)?.forEach((url) => URL.revokeObjectURL(url));
    local.delete(oldest);
  }
}

/** Local object URLs for a send's images, if this page sent it. */
export function localSendPreviews(clientRequestId: string | null | undefined): readonly string[] | null {
  return (clientRequestId && local.get(clientRequestId)) || null;
}

// The server addresses a send's uploads by one safe path segment
// (session_input_links._SAFE_REQUEST_ID).
const SAFE_REQUEST_ID = /^[A-Za-z0-9_][A-Za-z0-9._-]{0,63}$/;

/** Where the server serves image `index` of a send (24 h after the send; then 404). */
export function serverSendPreviewUrl(sessionId: string, clientRequestId: string | null | undefined, index: number): string | null {
  if (!clientRequestId || !SAFE_REQUEST_ID.test(clientRequestId)) return null;
  return `/api/sessions/${encodeURIComponent(sessionId)}/input-attachments/${clientRequestId}/${index}`;
}

/** The best URL for each of a send's images: local bytes, else the server's copy. */
export function sendPreviewUrls(
  sessionId: string,
  clientRequestId: string | null | undefined,
  count: number,
): (string | null)[] {
  const mine = localSendPreviews(clientRequestId);
  return Array.from({ length: count }, (_, index) => mine?.[index] ?? serverSendPreviewUrl(sessionId, clientRequestId, index));
}

/** Tests only. */
export function resetSendPreviewsForTest(): void {
  local.forEach((urls) => urls.forEach((url) => URL.revokeObjectURL(url)));
  local.clear();
}
