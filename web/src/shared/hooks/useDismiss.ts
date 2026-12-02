import { useEffect, type RefObject } from "react";
import { useClickOutside } from "./useClickOutside";
import { useLatest } from "./useLatest";

/** Closes a floating panel on Escape or a click outside `ref`. */
export function useDismiss(open: boolean, ref: RefObject<Element | null>, close: () => void) {
  const latestClose = useLatest(close);
  useClickOutside({ enabled: open, refs: [ref], onClickOutside: close });
  useEffect(() => {
    if (!open) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") latestClose.current();
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [open, latestClose]);
}
