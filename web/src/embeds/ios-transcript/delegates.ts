import { postToNative } from "./bridge";
import { parseFileTarget } from "../../shared/session/model/linkTargets";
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
    const preview = image.dataset.preview;
    if (preview) {
      delete image.dataset.preview;
      image.src = preview;
      return;
    }
    const original = image.closest("a.media-item")?.getAttribute("href");
    if (original && original !== image.getAttribute("src")) {
      image.src = original;
      return;
    }
    image.replaceWith(placeholder("media-placeholder", "Media unavailable"));
  } else if (fallback === FALLBACK_ATTACHMENT) {
    (image.parentElement ?? image).replaceWith(placeholder("attached-chip", "Image expired"));
  }
}

/// Any image the transcript draws (a sent attachment, one still sending, tool
/// or message media) opens full screen in the document itself: the app pane
/// cannot follow the thumbnail's link (Safari could not authenticate it), and
/// the bytes are already loaded here. A tap anywhere closes it.
function openImage(thumb: Element): boolean {
  const image = thumb.querySelector("img");
  if (!(image instanceof HTMLImageElement) || !image.src) return false;
  closeImage();
  const overlay = document.createElement("div");
  overlay.className = "image-lightbox";
  overlay.setAttribute("role", "dialog");
  overlay.setAttribute("aria-modal", "true");
  overlay.setAttribute("aria-label", image.alt || "Image");
  overlay.setAttribute("data-testid", "image-lightbox");
  const full = document.createElement("img");
  full.className = "image-lightbox__image";
  full.alt = image.alt || "Image";
  // The original where the row links one (media), else the picture shown.
  const href = thumb instanceof HTMLAnchorElement ? thumb.href : "";
  const shown = image.currentSrc || image.src;
  const isUpload = shown.startsWith("lh-media://server/api/sessions/");
  full.src = href && !isUpload ? href : shown;
  if (full.src !== shown) {
    const preview = document.createElement("img");
    preview.src = shown;
    preview.alt = "";
    preview.className = full.className;
    overlay.append(preview);
    full.hidden = true;
    full.addEventListener("load", () => {
      preview.remove();
      full.hidden = false;
    }, { once: true });
  }
  full.addEventListener("error", () => {
    if (full.src !== shown) full.src = shown;
  });
  const close = document.createElement("button");
  close.type = "button";
  close.className = "image-lightbox__close";
  close.setAttribute("aria-label", "Close image");
  close.textContent = "\u00d7";
  overlay.append(full, close);
  document.body.append(overlay);
  return true;
}

function closeImage(): boolean {
  const open = document.querySelectorAll(".image-lightbox");
  open.forEach((overlay) => overlay.remove());
  return open.length > 0;
}

function clicked(event: Event): void {
  const target = event.target;
  if (!(target instanceof Element)) return;
  const file = target.closest<HTMLButtonElement>("button.file-ref");
  if (file && event.isTrusted) {
    event.preventDefault();
    const link = parseFileTarget(file.title);
    const sessionId = document.body.dataset.previewSession;
    if (link && sessionId) postToNative({ type: "previewFile", sessionId, path: link.path, lines: link.lines });
    return;
  }
  if (target.closest(".image-lightbox")) {
    event.preventDefault();
    closeImage();
    return;
  }
  const thumb = target.closest(".attached-thumb, .media-item, .md-image");
  if (thumb && openImage(thumb)) {
    event.preventDefault();
    return;
  }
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
  doc.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && closeImage()) event.preventDefault();
  });
}
