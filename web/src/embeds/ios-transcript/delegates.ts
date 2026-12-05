// Behavior the transcript markup needs without inline handlers. The document's
// Content-Security-Policy runs only its own hashed script, so an `onerror` or
// `onclick` attribute in rendered HTML never runs; these listeners on the
// document do that work instead, for rows rendered at any time.

/// `data-fallback` on an <img>: what replaces it when its bytes do not load.
export const FALLBACK_MEDIA = "media";
export const FALLBACK_ATTACHMENT = "attachment";

function placeholder(className: string, text: string): HTMLSpanElement {
  const span = document.createElement("span");
  span.className = className;
  span.textContent = text;
  return span;
}

function imageFailed(event: Event): void {
  const image = event.target;
  if (!(image instanceof HTMLImageElement)) return;
  const fallback = image.getAttribute("data-fallback");
  if (fallback === FALLBACK_MEDIA) {
    image.replaceWith(placeholder("media-placeholder", "Media unavailable"));
  } else if (fallback === FALLBACK_ATTACHMENT) {
    (image.parentElement ?? image).replaceWith(placeholder("attached-chip", "Image expired"));
  }
}

function clicked(event: Event): void {
  const target = event.target;
  if (!(target instanceof Element)) return;
  const earlier = target.closest(".passive-earlier-btn");
  if (earlier) {
    const hidden = earlier.nextElementSibling;
    if (hidden instanceof HTMLElement) hidden.hidden = false;
    earlier.remove();
  }
}

/// Install once per document. `error` does not bubble, so it is caught on the
/// way down.
export function installDocumentDelegates(doc: Document = document): void {
  doc.addEventListener("error", imageFailed, true);
  doc.addEventListener("click", clicked);
}
