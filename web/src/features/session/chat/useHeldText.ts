import { useEffect, useRef, useState } from "react";

/** Long enough to read. */
const HOLD_MS = 1_000;

/** `text`, but each value stays up at least HOLD_MS and the newest waiting one wins, so short calls do not flicker the line. */
export function useHeldText(text: string): string {
  const [shown, setShown] = useState(text);
  const since = useRef(0);
  useEffect(() => {
    if (text === shown) return;
    const show = () => {
      since.current = Date.now();
      setShown(text);
    };
    const wait = since.current + HOLD_MS - Date.now();
    if (wait <= 0) {
      show();
      return;
    }
    const timer = window.setTimeout(show, wait);
    return () => window.clearTimeout(timer);
  }, [text, shown]);
  return shown;
}
