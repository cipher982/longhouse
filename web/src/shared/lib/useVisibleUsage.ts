import { useEffect, useRef } from "react";
import { sendUsage, type UsageAction } from "@/shared/api/telemetry";

// The key stays in this component. It prevents duplicate beacons on re-renders,
// mode changes and tab switches while allowing a new session in the same route.
export function useVisibleUsage(action: UsageAction, key: string | null) {
  const reported = useRef<string | null>(null);
  useEffect(() => {
    if (!window.__FUNNEL_USAGE__ || !key || reported.current === key) return;
    const report = () => {
      if (document.visibilityState !== "visible" || reported.current === key) return;
      reported.current = key;
      sendUsage(action);
    };
    report();
    if (reported.current !== key) {
      document.addEventListener("visibilitychange", report);
      return () => document.removeEventListener("visibilitychange", report);
    }
  }, [action, key]);
}
