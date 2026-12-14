import { act, render } from "@testing-library/react";
import { useRef } from "react";
import { describe, expect, it, vi } from "vitest";
import { useScrollToLoad } from "../useScrollToLoad";

interface Layout {
  clientHeight: number;
  scrollTop: number;
}

let exposed: { stalled: boolean; retry: () => void } | null = null;

function Harness({
  enabled = true,
  loading = false,
  onLoad,
  layout,
  contentKey,
}: {
  enabled?: boolean;
  loading?: boolean;
  onLoad: () => void;
  layout: Layout;
  contentKey: unknown;
}) {
  const rootRef = useRef<HTMLDivElement | null>(null);
  const attach = (node: HTMLDivElement | null) => {
    rootRef.current = node;
    if (!node) return;
    Object.defineProperty(node, "clientHeight", { configurable: true, get: () => layout.clientHeight });
    Object.defineProperty(node, "scrollTop", { configurable: true, get: () => layout.scrollTop });
  };
  exposed = useScrollToLoad({ rootRef, enabled, loading, onLoad, contentKey });
  return <div ref={attach} data-testid="root" />;
}

describe("useScrollToLoad", () => {
  it("loads ahead of the reader once they are within four screens of the top", () => {
    const onLoad = vi.fn();
    const layout = { clientHeight: 500, scrollTop: 5_000 };
    const { getByTestId } = render(<Harness onLoad={onLoad} layout={layout} contentKey="a" />);
    expect(onLoad).not.toHaveBeenCalled();

    layout.scrollTop = 2_100;
    getByTestId("root").dispatchEvent(new Event("scroll"));
    expect(onLoad).not.toHaveBeenCalled();

    layout.scrollTop = 1_900;
    getByTestId("root").dispatchEvent(new Event("scroll"));
    expect(onLoad).toHaveBeenCalledTimes(1);

    // In flight: more scrolling does not ask again.
    getByTestId("root").dispatchEvent(new Event("scroll"));
    expect(onLoad).toHaveBeenCalledTimes(1);
  });

  it("loads at once when the transcript opens short of four screens", () => {
    const onLoad = vi.fn();
    render(<Harness onLoad={onLoad} layout={{ clientHeight: 500, scrollTop: 300 }} contentKey="a" />);
    expect(onLoad).toHaveBeenCalledTimes(1);
  });

  it("loads the next page right after one lands that left the reader near the top", () => {
    // A page of tool calls folds into a short row: no scroll follows it.
    const onLoad = vi.fn();
    const layout = { clientHeight: 500, scrollTop: 100 };
    const { rerender } = render(<Harness onLoad={onLoad} layout={layout} contentKey="a" />);
    expect(onLoad).toHaveBeenCalledTimes(1);
    rerender(<Harness onLoad={onLoad} layout={layout} contentKey="a" loading />);
    layout.scrollTop = 180;
    rerender(<Harness onLoad={onLoad} layout={layout} contentKey="b" />);
    expect(onLoad).toHaveBeenCalledTimes(2);
  });

  it("does nothing while disabled", () => {
    const onLoad = vi.fn();
    render(<Harness enabled={false} onLoad={onLoad} layout={{ clientHeight: 500, scrollTop: 0 }} contentKey="a" />);
    expect(onLoad).not.toHaveBeenCalled();
  });

  it("stalls after two loads that bring nothing, and a retry loads again", () => {
    const onLoad = vi.fn();
    const layout = { clientHeight: 500, scrollTop: 0 };
    const { rerender } = render(<Harness onLoad={onLoad} layout={layout} contentKey="a" />);
    for (let i = 0; i < 2; i += 1) {
      rerender(<Harness onLoad={onLoad} layout={layout} contentKey="a" loading />);
      rerender(<Harness onLoad={onLoad} layout={layout} contentKey="a" />);
    }
    expect(onLoad).toHaveBeenCalledTimes(2);
    expect(exposed?.stalled).toBe(true);

    act(() => exposed?.retry());
    expect(onLoad).toHaveBeenCalledTimes(3);
    expect(exposed?.stalled).toBe(false);
  });
  it("a pull up at the top loads again after a stall, with no click", () => {
    // At the very top a wheel moves nothing, so no scroll event comes.
    const onLoad = vi.fn();
    const layout = { clientHeight: 500, scrollTop: 0 };
    const { rerender, getByTestId } = render(<Harness onLoad={onLoad} layout={layout} contentKey="a" />);
    for (let i = 0; i < 2; i += 1) {
      rerender(<Harness onLoad={onLoad} layout={layout} contentKey="a" loading />);
      rerender(<Harness onLoad={onLoad} layout={layout} contentKey="a" />);
    }
    expect(exposed?.stalled).toBe(true);

    act(() => {
      getByTestId("root").dispatchEvent(new WheelEvent("wheel", { deltaY: -40 }));
    });
    expect(onLoad).toHaveBeenCalledTimes(3);
    expect(exposed?.stalled).toBe(false);
  });

  it("ignores a wheel down, and a pull up far from the top", () => {
    const onLoad = vi.fn();
    const layout = { clientHeight: 500, scrollTop: 0 };
    const { rerender, getByTestId } = render(<Harness onLoad={onLoad} layout={layout} contentKey="a" />);
    for (let i = 0; i < 2; i += 1) {
      rerender(<Harness onLoad={onLoad} layout={layout} contentKey="a" loading />);
      rerender(<Harness onLoad={onLoad} layout={layout} contentKey="a" />);
    }
    act(() => {
      getByTestId("root").dispatchEvent(new WheelEvent("wheel", { deltaY: 40 }));
    });
    expect(exposed?.stalled).toBe(true);
    layout.scrollTop = 5_000;
    act(() => {
      getByTestId("root").dispatchEvent(new WheelEvent("wheel", { deltaY: -40 }));
    });
    expect(exposed?.stalled).toBe(true);
    expect(onLoad).toHaveBeenCalledTimes(2);
  });
});
