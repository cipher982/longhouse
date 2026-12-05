import { useHeartbeat } from "@/shared/hooks/useHeartbeat";
import type { StatusLampState } from "@/shared/instruments/StatusLamp";

/** A rail row's status dot; a working dot blinks on the shared heartbeat. */
export function RailDot({ state }: { state: StatusLampState }) {
  useHeartbeat(state === "working");
  return <span className="session-rail__dot" data-state={state} aria-hidden="true" />;
}
