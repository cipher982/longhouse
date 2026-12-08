import { useRef } from "react";

import { useImageLightbox } from "@/shared/ui/ImageLightbox";

import { COMPOSER_ATTACHMENT_LIMITS, type ComposerAttachment } from "./useComposerAttachments";
import "./attachment-tray.css";

// Any image the browser can decode; it is re-encoded before upload.
const ACCEPT = "image/*";

interface Props {
  attachments: ComposerAttachment[];
  onAddFiles: (files: FileList | File[]) => void;
  onRemove: (clientId: string) => void;
  isCompressing?: boolean;
  error?: string | null;
  onClearError?: () => void;
  disabled?: boolean;
  addDisabled?: boolean;
  /** The dock splits the tray: the add button sits at the start of the
   * one-row composer, thumbnails and errors above it. */
  showAdd?: boolean;
  showThumbs?: boolean;
}

export function AttachmentTray({
  attachments,
  onAddFiles,
  onRemove,
  isCompressing = false,
  error,
  onClearError,
  disabled,
  addDisabled,
  showAdd = true,
  showThumbs = true,
}: Props) {
  const inputRef = useRef<HTMLInputElement>(null);
  const { open, lightbox } = useImageLightbox();
  const slotsLeft = COMPOSER_ATTACHMENT_LIMITS.maxAttachments - attachments.length;
  const canAdd = showAdd && !disabled && !addDisabled && slotsLeft > 0;

  return (
    <div
      className={`session-chat-attachment-tray${showThumbs ? "" : " session-chat-attachment-tray--add-only"}`}
      data-testid={showThumbs ? "attachment-tray" : "attachment-add"}
    >
      {(showThumbs ? attachments : []).map((a) => (
        <div key={a.clientId} className="session-chat-attachment-tray__item">
          <button
            type="button"
            className="session-chat-attachment-tray__open"
            onClick={() => open(a.previewUrl, a.filename)}
            aria-label={`View ${a.filename}`}
            data-testid="attachment-tray-open"
          >
            <img src={a.previewUrl} alt={a.filename} className="session-chat-attachment-tray__thumb" />
          </button>
          <button
            type="button"
            className="session-chat-attachment-tray__remove"
            onClick={() => onRemove(a.clientId)}
            aria-label={`Remove ${a.filename}`}
            disabled={disabled}
          >
            ×
          </button>
        </div>
      ))}
      {canAdd ? (
        <button
          type="button"
          className="session-chat-attachment-tray__add"
          onClick={() => inputRef.current?.click()}
          disabled={isCompressing}
          aria-label="Attach images"
        >
          {isCompressing ? "…" : "+"}
        </button>
      ) : null}
      <input
        ref={inputRef}
        type="file"
        accept={ACCEPT}
        multiple
        hidden
        onChange={(e) => {
          if (e.target.files?.length) onAddFiles(e.target.files);
          e.target.value = "";
        }}
      />
      {lightbox}
      {showThumbs && error ? (
        <div
          className="session-chat-attachment-tray__error"
          role="alert"
          onClick={onClearError}
        >
          {error}
        </div>
      ) : null}
    </div>
  );
}
