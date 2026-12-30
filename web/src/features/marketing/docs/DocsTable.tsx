import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";

interface DocsTableProps {
  /**
   * "cards" stacks each row into a labeled block on narrow viewports so
   * descriptions never vanish off-screen. "matrix" keeps columns aligned and
   * adds a visible horizontal scroll cue when the table overflows.
   */
  variant?: "cards" | "matrix";
  children: ReactNode;
}

export function DocsTable({ variant = "cards", children }: DocsTableProps) {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const [scrollState, setScrollState] = useState({
    overflowing: false,
    canScrollLeft: false,
    canScrollRight: false,
  });

  const updateScroll = useCallback(() => {
    const el = scrollRef.current;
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
    const el = scrollRef.current;
    if (!el) return;
    updateScroll();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(updateScroll);
    observer.observe(el);
    return () => observer.disconnect();
  }, [updateScroll]);

  return (
    <div className={`docs-table-wrap docs-table-${variant}`}>
      {variant === "matrix" && scrollState.overflowing && (
        <div className="docs-table-scroll-bar" aria-hidden="true">
          <span className="docs-scroll-hint">
            {scrollState.canScrollRight ? "Scroll table →" : "← Scroll table"}
          </span>
        </div>
      )}
      <div
        className="docs-table-scroll-outer"
        data-scroll-left={scrollState.canScrollLeft ? "true" : undefined}
        data-scroll-right={scrollState.canScrollRight ? "true" : undefined}
      >
        <div ref={scrollRef} className="docs-table-scroll" onScroll={updateScroll}>
          {children}
        </div>
      </div>
    </div>
  );
}
