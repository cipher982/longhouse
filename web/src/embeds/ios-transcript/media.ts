import { FALLBACK_MEDIA } from "./delegates";
import { escapeHtml } from "./escape";
import type { MediaRef } from "./types";

export function mediaStrip(media: MediaRef[] | null | undefined): string {
  const items = (media || [])
    .map((ref) => {
      const upload = ref?.uploadUrl?.startsWith("lh-media://server/") ? ref.uploadUrl : undefined;
      const source = upload ?? ref?.url;
      if (!ref || !source) {
        const label = ref && ref.mediaState === "pending" ? "Media pending" : "Media unavailable";
        return `<span class="media-placeholder">${escapeHtml(label)}</span>`;
      }
      const href = ref.blobUrl || ref.url || source;
      const preview = upload && ref.url && ref.url !== href ? ` data-preview="${escapeHtml(ref.url)}"` : "";
      const alt = "Session media " + String(ref.sha256 || "").slice(0, 12);
      const hasDimensions =
        Number.isInteger(ref.width) && (ref.width as number) > 0 && Number.isInteger(ref.height) && (ref.height as number) > 0;
      const dimensions = hasDimensions ? ` width="${ref.width}" height="${ref.height}"` : "";
      // The box is sized before the image arrives and never again: declared
      // dimensions give its true ratio, an undeclared image gets a 4:3 box the
      // image is fitted into. Either way the row does not change height when
      // the bytes land, so nothing the reader is looking at moves.
      const ratio = hasDimensions ? `${ref.width} / ${ref.height}` : "4 / 3";
      const animated = String(ref.mimeType || "")
        .toLowerCase()
        .startsWith("image/gif")
        ? '<span class="media-animated">Animated still</span>'
        : "";
      return `
          <a class="media-item" style="aspect-ratio: ${ratio}" href="${escapeHtml(href)}" target="_blank" rel="noreferrer noopener">
            <img src="${escapeHtml(source)}"${preview} alt="${escapeHtml(alt)}" loading="lazy"${dimensions} data-fallback="${FALLBACK_MEDIA}">
            ${animated}
          </a>
        `;
    })
    .join("");
  return items ? `<div class="media-strip">${items}</div>` : "";
}
