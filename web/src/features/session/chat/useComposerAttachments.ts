import { useCallback, useEffect, useRef, useState } from "react";

import { compressImageForUpload, ImageCompressionError } from "./imageCompression";

const MAX_ATTACHMENTS = 4;
const MAX_BYTES = 2 * 1024 * 1024;
const ALLOWED_MIME = new Set(["image/png", "image/jpeg", "image/webp", "image/gif"]);

export interface ComposerAttachment {
  /** Stable client-side id for keyed React lists; not sent to the server. */
  clientId: string;
  filename: string;
  mimeType: string;
  byteSize: number;
  /** Object URL for thumbnail preview. Revoked when the attachment is dropped. */
  previewUrl: string;
  blob: Blob;
}

export interface UseComposerAttachmentsApi {
  attachments: ComposerAttachment[];
  addFiles: (files: FileList | File[]) => Promise<void>;
  removeAttachment: (clientId: string) => void;
  /** Restores persisted bytes when local outbox persistence itself fails. */
  restore: (attachments: { blob: Blob; filename: string }[]) => void;
  clear: () => void;
  isCompressing: boolean;
  error: string | null;
  clearError: () => void;
}

type UnsentAttachment = Pick<ComposerAttachment, "filename" | "mimeType" | "byteSize" | "blob">;

/**
 * Unsent images, per session, for the life of the page. The session composer
 * remounts whenever the user opens another session; its text draft survives
 * that in sessionStorage, and its images survive it here. Bytes are too large
 * for sessionStorage, so a reload still drops them.
 */
const unsentAttachments = new Map<string, UnsentAttachment[]>();

/** An explicit sign-out leaves nothing behind. */
export function clearUnsentAttachments(): void {
  unsentAttachments.clear();
}

let restoredCounter = 0;
function withPreview(attachment: UnsentAttachment): ComposerAttachment {
  restoredCounter += 1;
  return {
    ...attachment,
    clientId: `att-kept-${restoredCounter}`,
    previewUrl: URL.createObjectURL(attachment.blob),
  };
}

/**
 * `sessionId` keeps unsent images for that session across a remount; `keep`
 * turns that off, as for the text draft, while a queued message is being
 * edited (its images already have a durable home in the outbox).
 */
export function useComposerAttachments(
  sessionId?: string,
  keep = true,
): UseComposerAttachmentsApi {
  // Ref is the source of truth so concurrent compress operations agree on the
  // current count; state mirrors it for render. React 18's batching makes a
  // pure setState(prev=>...) callback unreliable as a "read latest" path.
  const ref = useRef<ComposerAttachment[]>([]);
  const [attachments, setAttachmentsState] = useState<ComposerAttachment[]>(() => {
    ref.current = (sessionId ? unsentAttachments.get(sessionId) ?? [] : []).map(withPreview);
    return [...ref.current];
  });
  const [isCompressing, setIsCompressing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const counterRef = useRef(0);
  const mountedRef = useRef(true);

  const sync = useCallback(() => {
    if (!mountedRef.current) return;
    setAttachmentsState([...ref.current]);
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    // A remount that found the previews already revoked (StrictMode's
    // rehearsal unmount) takes the kept images again.
    if (ref.current.length === 0 && sessionId) {
      const kept = unsentAttachments.get(sessionId);
      if (kept?.length) {
        ref.current = kept.map(withPreview);
        setAttachmentsState([...ref.current]);
      }
    }
    return () => {
      mountedRef.current = false;
      ref.current.forEach((a) => URL.revokeObjectURL(a.previewUrl));
      ref.current = [];
    };
  }, [sessionId]);

  useEffect(() => {
    if (!sessionId || !keep) return;
    if (attachments.length > 0) {
      unsentAttachments.set(
        sessionId,
        attachments.map(({ filename, mimeType, byteSize, blob }) => ({ filename, mimeType, byteSize, blob })),
      );
    } else {
      unsentAttachments.delete(sessionId);
    }
  }, [attachments, keep, sessionId]);

  const addFiles = useCallback(
    async (files: FileList | File[]) => {
      const incoming = Array.from(files);
      if (!incoming.length) return;
      setError(null);
      setIsCompressing(true);
      try {
        const slotsLeft = MAX_ATTACHMENTS - ref.current.length;
        if (slotsLeft <= 0) {
          setError(`max ${MAX_ATTACHMENTS} attachments`);
          return;
        }
        for (const file of incoming.slice(0, slotsLeft)) {
          // Every image is re-encoded before upload, so the input only has to
          // be an image this browser can decode (HEIC on Safari, AVIF), as on
          // iOS. The server's allowlist applies to what is uploaded. SVG is
          // markup, not a bitmap, and is refused on both clients.
          if (!file.type.startsWith("image/") || file.type === "image/svg+xml") {
            setError(`unsupported type: ${file.type || file.name}`);
            continue;
          }
          try {
            const compressed = await compressImageForUpload(file);
            if (!ALLOWED_MIME.has(compressed.mimeType)) {
              setError(`unsupported type: ${compressed.mimeType}`);
              continue;
            }
            if (compressed.byteSize > MAX_BYTES) {
              setError(
                `${file.name} is still ${Math.round(compressed.byteSize / 1024)}KB after compression (max 2 MB)`,
              );
              continue;
            }
            counterRef.current += 1;
            ref.current.push({
              clientId: `att-${counterRef.current}`,
              filename: file.name,
              mimeType: compressed.mimeType,
              byteSize: compressed.byteSize,
              previewUrl: URL.createObjectURL(compressed.blob),
              blob: compressed.blob,
            });
          } catch (err) {
            if (err instanceof ImageCompressionError) {
              setError(err.message);
            } else {
              setError(err instanceof Error ? err.message : "could not process image");
            }
          }
        }
        // Cap defensively in case the loop somehow over-pushed; revoke any
        // overflow previews so we don't leak object URLs.
        if (ref.current.length > MAX_ATTACHMENTS) {
          const overflow = ref.current.slice(MAX_ATTACHMENTS);
          overflow.forEach((a) => URL.revokeObjectURL(a.previewUrl));
          ref.current = ref.current.slice(0, MAX_ATTACHMENTS);
        }
        sync();
      } finally {
        if (mountedRef.current) setIsCompressing(false);
      }
    },
    [sync],
  );

  const removeAttachment = useCallback(
    (clientId: string) => {
      const target = ref.current.find((a) => a.clientId === clientId);
      if (target) URL.revokeObjectURL(target.previewUrl);
      ref.current = ref.current.filter((a) => a.clientId !== clientId);
      sync();
    },
    [sync],
  );
  const restore = useCallback(
    (nextAttachments: { blob: Blob; filename: string }[]) => {
      ref.current.forEach((attachment) => URL.revokeObjectURL(attachment.previewUrl));
      ref.current = nextAttachments.slice(0, MAX_ATTACHMENTS).map((attachment, index) => ({
        clientId: `att-restored-${Date.now()}-${index}`,
        filename: attachment.filename,
        mimeType: attachment.blob.type || "application/octet-stream",
        byteSize: attachment.blob.size,
        previewUrl: URL.createObjectURL(attachment.blob),
        blob: attachment.blob,
      }));
      sync();
    },
    [sync],
  );

  const clear = useCallback(() => {
    ref.current.forEach((a) => URL.revokeObjectURL(a.previewUrl));
    ref.current = [];
    sync();
    setError(null);
  }, [sync]);

  const clearError = useCallback(() => setError(null), []);

  return { attachments, addFiles, removeAttachment, restore, clear, isCompressing, error, clearError };
}

export const COMPOSER_ATTACHMENT_LIMITS = {
  maxAttachments: MAX_ATTACHMENTS,
  maxBytes: MAX_BYTES,
  allowedMime: ALLOWED_MIME,
} as const;
