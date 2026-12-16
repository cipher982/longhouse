/**
 * The status bulb: "is the agent doing anything?" beside the composer's NOW
 * line, and the state vocabulary the session rail and timeline rows share.
 * Timeline rows show the same states as a Hearth fire (hearth/Hearth.tsx).
 * CSS lives in the ".status-lamp__bulb" block of instruments.css. State is
 * carried by treatment, never by hue alone, and the bulb always sits beside a
 * text label its surface supplies:
 *
 *   working  lit bulb with a halo that blinks on the shared beat
 *   waiting  steady ember bulb (the one loud state)
 *   idle     solid ash bulb
 *   unknown  hollow ring: no current evidence either way
 *   ended    a flat line, the most receded
 *   done     solid sage bulb (an unread Console result that finished)
 *   failed   solid ember bulb (a fact, not a request)
 */

import { useHeartbeat } from "@/shared/hooks/useHeartbeat";

export type StatusLampState =
  | "working"
  | "waiting"
  | "idle"
  | "unknown"
  | "ended"
  | "done"
  | "failed";

/** The bulb alone, for a surface that sets its own label (composer head). */
export function StatusBulb({ state }: { state: StatusLampState }) {
  useHeartbeat(state === "working");
  return <span className="status-lamp__bulb" data-state={state} aria-hidden="true" />;
}
