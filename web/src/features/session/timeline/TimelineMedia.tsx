import { useState } from "react";
import type { AgentEvent, AgentEventMediaRef } from "@/shared/api/agents";
import { opensFullScreen, useImageLightbox } from "@/shared/ui/ImageLightbox";
import type { OutboxAttachmentSummary } from "../OutboxRow";

export function mediaRefsForEvents(...events: Array<AgentEvent | null | undefined>): AgentEventMediaRef[] {
  const refs: AgentEventMediaRef[] = [];
  const seen = new Set<string>();
  for (const event of events) {
    for (const ref of event?.media_refs ?? []) {
      const key = `${ref.sha256}:${ref.thumb_url || ref.blob_url}`;
      if (seen.has(key)) continue;
      seen.add(key);
      refs.push(ref);
    }
  }
  return refs;
}

// The preview is a downscale of the original, so the original's dimensions
// give the tile its ratio before any bytes arrive and the row never reflows.
function mediaAspectRatio(ref: AgentEventMediaRef): string | undefined {
  return ref.width && ref.height ? `${ref.width} / ${ref.height}` : undefined;
}

export function MediaStrip({
  mediaRefs,
  variant = "message",
}: {
  mediaRefs: AgentEventMediaRef[];
  variant?: "message" | "tool";
}) {
  // A preview that cannot load is a state the row has to show, not a broken
  // image glyph. Keyed per rendering, so a re-render retries once.
  const [failed, setFailed] = useState<ReadonlySet<string>>(() => new Set());
  const { open, lightbox } = useImageLightbox();
  if (mediaRefs.length === 0) return null;
  return (
    <div className={`tl-media tl-media--${variant}`} data-testid="session-event-media">
      {mediaRefs.map((ref) => {
        const key = `${ref.sha256}:${ref.blob_url}:${ref.thumb_url || ""}`;
        const present = ref.media_state === "present";
        const imageLike = !ref.mime_type || ref.mime_type.startsWith("image/");
        if (!present || !imageLike) {
          return (
            <span key={key} className="tl-media__placeholder">
              {ref.media_state === "pending" ? "Media pending" : "Media unavailable"}
            </span>
          );
        }
        if (failed.has(key)) return <MissingTile key={key} label="Media unavailable" ratio={mediaAspectRatio(ref)} />;
        // Only a generated preview is a still; the original GIF still animates.
        const animatedStill = ref.mime_type === "image/gif" && Boolean(ref.thumb_url);
        return (
          <a
            key={key}
            className="tl-media__item"
            href={ref.blob_url}
            target="_blank"
            rel="noreferrer noopener"
            {...opensFullScreen(open, ref.blob_url, `Session media ${ref.sha256.slice(0, 12)}`)}
          >
            <img
              className="tl-media__image"
              src={ref.thumb_url || ref.blob_url}
              alt={`Session media ${ref.sha256.slice(0, 12)}`}
              loading="lazy"
              decoding="async"
              width={ref.width ?? undefined}
              height={ref.height ?? undefined}
              style={{ aspectRatio: mediaAspectRatio(ref) }}
              onError={() => setFailed((previous) => new Set(previous).add(key))}
            />
            {animatedStill ? <span className="tl-media__note">Animated · first frame</span> : null}
          </a>
        );
      })}
      {lightbox}
    </div>
  );
}

/**
 * An image that would not load keeps the tile's footprint, so the row it sits
 * in never changes height after it drew: content the reader is looking at
 * below it stays where it was.
 */
function MissingTile({ label, ratio }: { label: string; ratio?: string }) {
  return (
    <span className="tl-media__item tl-media__missing" style={{ aspectRatio: ratio }}>
      {label}
    </span>
  );
}

export function AttachedImages({ urls, count }: { urls: readonly string[]; count: number }) {
  const [failed, setFailed] = useState<ReadonlySet<string>>(() => new Set());
  const { open, lightbox } = useImageLightbox();
  if (urls.length === 0) {
    return (
      <div className="tl-msg__attached" data-testid="session-attached-images">
        {count === 1 ? "1 image attached" : `${count} images attached`}
      </div>
    );
  }
  return (
    <div className="tl-media tl-media--message" data-testid="session-attached-thumbs">
      {urls.map((url) => failed.has(url) ? (
        <MissingTile key={url} label="Image unavailable" />
      ) : (
        <a
          key={url}
          className="tl-media__item"
          href={url}
          target="_blank"
          rel="noreferrer noopener"
          {...opensFullScreen(open, url, "Attached image")}
        >
          <img
            className="tl-media__image"
            src={url}
            alt="Attached image"
            loading="lazy"
            decoding="async"
            onError={() => setFailed((prev) => new Set(prev).add(url))}
          />
        </a>
      ))}
      {lightbox}
    </div>
  );
}

/**
 * The images of a send the transcript has not echoed yet, drawn the way the
 * echo will draw them: from this page's own bytes while it has them, else
 * from the server's copy of the upload. An image with no URL, or one that
 * will not load, falls back to its name.
 */
export function SendAttachments({ attachments }: { attachments: readonly OutboxAttachmentSummary[] }) {
  const [failed, setFailed] = useState<ReadonlySet<number>>(() => new Set());
  const { open, lightbox } = useImageLightbox();
  return (
    <div className="tl-media tl-media--message tl-msg__outbox-attachments" aria-label="Attachments" data-testid="session-outbox-attachments">
      {attachments.map((attachment, index) => {
        const url = attachment.previewUrl;
        const key = `${index}:${attachment.filename}:${attachment.byteSize ?? ""}`;
        if (!url || failed.has(index)) {
          return (
            <span key={key} className="tl-msg__outbox-attachment-name">
              {attachment.filename}
            </span>
          );
        }
        return (
          <a
            key={key}
            className="tl-media__item"
            href={url}
            target="_blank"
            rel="noreferrer noopener"
            {...opensFullScreen(open, url, attachment.filename || "Attached image")}
          >
            <img
              className="tl-media__image"
              src={url}
              alt={attachment.filename || "Attached image"}
              decoding="async"
              onError={() => setFailed((prev) => new Set(prev).add(index))}
            />
          </a>
        );
      })}
      {lightbox}
    </div>
  );
}
