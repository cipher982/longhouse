import { useEffect, useRef, useState } from "react";
import { copyToClipboard } from "@/shared/lib/clipboard";
import { COPIED_MS, COPY_MARK_PATHS } from "@/shared/session/copyMark";

/**
 * Copies one whole message as its source: Markdown for a reply, the words as
 * typed for a prompt. It copies the full text even while the row shows only
 * the start of a long message.
 */
export function CopyMessageButton({ text }: { text: string }) {
  const [state, setState] = useState<"idle" | "copied" | "failed">("idle");
  const timerRef = useRef<number | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    };
  }, []);

  const handleCopy = async (event: React.MouseEvent<HTMLButtonElement>) => {
    event.stopPropagation();
    const didCopy = await copyToClipboard(text);
    if (!mountedRef.current) return;
    setState(didCopy ? "copied" : "failed");
    if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    timerRef.current = window.setTimeout(() => setState("idle"), COPIED_MS);
  };

  const status = state === "copied" ? "Copied" : state === "failed" ? "Copy failed" : "";
  return (
    <span className="tl-msg__copy" data-copy-state={state}>
      <button
        type="button"
        className="tl-msg__copy-button"
        aria-label="Copy message"
        title={status || "Copy message"}
        onClick={handleCopy}
      >
        <svg
          width="15"
          height="15"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.75"
          strokeLinecap="round"
          strokeLinejoin="round"
          aria-hidden="true"
          focusable="false"
        >
          {COPY_MARK_PATHS[state === "copied" ? "copied" : "copy"].map((d) => (
            <path key={d} d={d} />
          ))}
        </svg>
      </button>
      <span className="sr-only" aria-live="polite">
        {status}
      </span>
    </span>
  );
}
