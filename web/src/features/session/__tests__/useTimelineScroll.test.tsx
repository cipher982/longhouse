/**
 * The reader's place is remembered from row geometry, which costs a layout
 * read of the rows near the top of the viewport. It is only used while the
 * reader is away from the bottom, so a live commit while pinned should not
 * read it at all, and one while away should read it once.
 */
import { act, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { TimelineItem } from "@/shared/session/model";
import { useTimelineScroll } from "../timeline/useTimelineScroll";

const message = (id: number) =>
  ({ kind: "message", event: { id, role: "assistant", content_text: `row ${id}` } }) as unknown as TimelineItem;

function Harness({ items }: { items: TimelineItem[] }) {
  const scroll = useTimelineScroll({
    items,
    loadedEntries: items.length,
    hasPreviousPage: false,
    isFetchingPreviousPage: false,
    onFetchPreviousPage: () => {},
    hasDock: false,
    outbox: [],
    eventFilter: "all",
    searchQuery: "",
    foldsWork: false,
  });
  return (
    <div ref={scroll.paneRef}>
      <div data-testid="list" ref={scroll.attachScrollContainer}>
        <div ref={scroll.setRowsElement}>
          {items.map((item) => (
            <div key={(item as { event: { id: number } }).event.id} id={`event-${(item as { event: { id: number } }).event.id}`} />
          ))}
        </div>
      </div>
      <div ref={scroll.dockRef} />
    </div>
  );
}

/** Gives the list scroll geometry jsdom does not have. */
function geometry(list: HTMLElement) {
  let top = 1_500;
  let height = 2_000;
  Object.defineProperty(list, "scrollHeight", { configurable: true, get: () => height });
  Object.defineProperty(list, "clientHeight", { configurable: true, get: () => 500 });
  Object.defineProperty(list, "scrollTop", {
    configurable: true,
    get: () => top,
    set: (value: number) => {
      top = value;
    },
  });
  return {
    top: () => top,
    /** Moves the page before its scroll event has run. */
    move(value: number) {
      top = value;
    },
    grow(px: number) {
      height += px;
    },
    scrollTo(value: number) {
      top = value;
      act(() => {
        list.dispatchEvent(new Event("scroll"));
      });
    },
  };
}

describe("useTimelineScroll reading anchor", () => {
  afterEach(() => vi.restoreAllMocks());

  const items = (count: number) => Array.from({ length: count }, (_, i) => message(i + 1));

  it("reads no row geometry for the reader's place while pinned to the bottom", () => {
    const view = render(<Harness items={items(5)} />);
    const list = view.getByTestId("list");
    geometry(list).scrollTo(1_500);
    const reads = vi.spyOn(list, "getBoundingClientRect");
    view.rerender(<Harness items={items(6)} />);
    expect(reads).not.toHaveBeenCalled();
  });

  it("reads it once per commit while the reader is away", () => {
    const view = render(<Harness items={items(5)} />);
    const list = view.getByTestId("list");
    const scroll = geometry(list);
    scroll.scrollTo(1_500);
    scroll.scrollTo(200);
    const reads = vi.spyOn(list, "getBoundingClientRect");
    view.rerender(<Harness items={items(6)} />);
    expect(reads).toHaveBeenCalledTimes(1);
  });

  it("leaves a scroll up alone when a resize callback runs before its scroll event", () => {
    const callbacks: (() => void)[] = [];
    vi.stubGlobal("ResizeObserver", class {
      constructor(callback: () => void) {
        callbacks.push(callback);
      }
      observe() {}
      unobserve() {}
      disconnect() {}
    });
    try {
      const view = render(<Harness items={items(5)} />);
      const scroll = geometry(view.getByTestId("list"));
      const resized = () => act(() => callbacks.forEach((callback) => callback()));
      scroll.scrollTo(1_500);
      // Content that grew keeps a pinned page at its end.
      scroll.grow(100);
      resized();
      expect(scroll.top()).toBe(2_100);
      scroll.scrollTo(1_600);
      scroll.move(1_360);
      resized();
      expect(scroll.top()).toBe(1_360);
    } finally {
      vi.unstubAllGlobals();
    }
  });
});
