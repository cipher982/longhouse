import { useCallback, useEffect, useRef, useState, type MouseEvent, type ReactNode } from "react";
import { createPortal } from "react-dom";

import "./image-lightbox.css";

interface Shown {
  src: string;
  alt: string;
}

/**
 * One image, full screen, over everything. Escape, the Close button or a
 * click outside the picture closes it, and focus goes back to whatever opened
 * it. Nothing underneath changes, so a half-typed draft is still there.
 */
export function ImageLightbox({ src, alt, onClose }: Shown & { onClose: () => void }) {
  const closeRef = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    const returnTo = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    closeRef.current?.focus({ preventScroll: true });
    // Capture phase, and stopped: Escape here closes the picture and nothing
    // underneath it (a popover, a drawer).
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      event.stopPropagation();
      onClose();
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => {
      window.removeEventListener("keydown", onKeyDown, true);
      returnTo?.focus({ preventScroll: true });
    };
  }, [onClose]);

  return createPortal(
    <div
      className="image-lightbox"
      role="dialog"
      aria-modal="true"
      aria-label={alt}
      data-testid="image-lightbox"
      onClick={onClose}
    >
      <img
        className="image-lightbox__image"
        src={src}
        alt={alt}
        decoding="async"
        onClick={(event) => event.stopPropagation()}
      />
      <button
        ref={closeRef}
        type="button"
        className="image-lightbox__close"
        aria-label="Close image"
        data-testid="image-lightbox-close"
        onClick={(event) => {
          event.stopPropagation();
          onClose();
        }}
      >
        ×
      </button>
    </div>,
    document.body,
  );
}

/** `open(src)` shows that image full screen; render `lightbox` once. */
export function useImageLightbox(): { open: (src: string, alt?: string) => void; lightbox: ReactNode } {
  const [shown, setShown] = useState<Shown | null>(null);
  const open = useCallback((src: string, alt = "Image") => setShown({ src, alt }), []);
  const close = useCallback(() => setShown(null), []);
  return {
    open,
    lightbox: shown ? <ImageLightbox src={shown.src} alt={shown.alt} onClose={close} /> : null,
  };
}

/**
 * Props for a thumbnail that opens full screen: a plain click opens the
 * lightbox; a modified click (new tab, download) keeps the browser's own
 * behaviour when the thumbnail is a link.
 */
export function opensFullScreen(open: (src: string, alt?: string) => void, src: string, alt?: string) {
  return {
    onClick: (event: MouseEvent) => {
      if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) {
        return;
      }
      event.preventDefault();
      event.stopPropagation();
      open(src, alt);
    },
  };
}
