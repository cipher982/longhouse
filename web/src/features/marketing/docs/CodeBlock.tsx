import { useCallback, useEffect, useRef, useState } from "react";
import { trackAcquisitionEvent } from "../analytics";

interface CodeBlockProps {
  children: string;
  title?: string;
}

export function CodeBlock({ children, title }: CodeBlockProps) {
  const [copied, setCopied] = useState(false);
  const [scrollState, setScrollState] = useState({
    overflowing: false,
    canScrollLeft: false,
    canScrollRight: false,
  });
  const preRef = useRef<HTMLPreElement | null>(null);

  const updateScrollState = useCallback(() => {
    const el = preRef.current;
    if (!el) return;
    const maxScroll = el.scrollWidth - el.clientWidth;
    const overflowing = maxScroll > 2;
    const canScrollLeft = overflowing && el.scrollLeft > 2;
    const canScrollRight = overflowing && el.scrollLeft < maxScroll - 2;
    setScrollState((prev) =>
      prev.overflowing === overflowing &&
      prev.canScrollLeft === canScrollLeft &&
      prev.canScrollRight === canScrollRight
        ? prev
        : { overflowing, canScrollLeft, canScrollRight },
    );
  }, []);

  useEffect(() => {
    const el = preRef.current;
    if (!el) return;
    updateScrollState();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(updateScrollState);
    observer.observe(el);
    return () => observer.disconnect();
  }, [children, updateScrollState]);

  const copyToClipboard = async (text: string): Promise<boolean> => {
    if (navigator.clipboard?.writeText) {
      try {
        await navigator.clipboard.writeText(text);
        return true;
      } catch {
        // Fall through to the legacy path for restricted clipboard contexts.
      }
    }

    const textarea = document.createElement("textarea");
    textarea.value = text;
    textarea.setAttribute("readonly", "");
    textarea.style.position = "fixed";
    textarea.style.left = "-9999px";
    document.body.appendChild(textarea);
    textarea.select();
    try {
      return document.execCommand("copy");
    } finally {
      document.body.removeChild(textarea);
    }
  };

  const handleCopy = async () => {
    const command = children.trim();
    const copiedCommand = await copyToClipboard(command);
    if (!copiedCommand) {
      return;
    }
    const installer = command.includes("get.longhouse.ai/install.sh") || command.includes("control.longhouse.ai/install.sh");
    if (installer || command.includes("longhouse machine repair --repair-service")) {
      trackAcquisitionEvent("docs_command_copy", {
        surface: "docs",
        command: installer ? "install_sh" : "connect_install",
        title: title ?? null,
      });
    }
    setCopied(true);
    setTimeout(() => setCopied(false), 2000);
  };

  return (
    <div className="docs-codeblock">
      <div className="docs-codeblock-header">
        {title ? <span className="docs-codeblock-title">{title}</span> : <span />}
        <div className="docs-codeblock-actions">
          {scrollState.overflowing && (
            <span className="docs-scroll-hint" aria-hidden="true">
              {scrollState.canScrollRight ? "Scroll →" : "← Scroll"}
            </span>
          )}
          <button
            className="docs-codeblock-copy"
            onClick={handleCopy}
            aria-label="Copy to clipboard"
          >
            {copied ? (
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2">
                <polyline points="20 6 9 17 4 12" />
              </svg>
            ) : (
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2">
                <rect x="9" y="9" width="13" height="13" rx="2" ry="2" />
                <path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" />
              </svg>
            )}
            {copied ? "Copied" : "Copy"}
          </button>
        </div>
      </div>
      <div
        className="docs-codeblock-scroll"
        data-scroll-left={scrollState.canScrollLeft ? "true" : undefined}
        data-scroll-right={scrollState.canScrollRight ? "true" : undefined}
      >
        <pre ref={preRef} onScroll={updateScrollState}>
          <code>{children.trim()}</code>
        </pre>
      </div>
    </div>
  );
}
