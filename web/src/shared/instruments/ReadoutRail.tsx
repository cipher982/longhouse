/**
 * Instrument (Signal restyle). One isolated component +
 * the ".instrument-readout-rail"/".instrument-readout*" CSS block in
 * styles/instruments.css — both deletable together in one commit.
 *
 * A glass column of Nixie readouts beside the transcript on wide viewports
 * (>= 1180px; hidden below that in CSS), opened from the session header's
 * readouts toggle. Ships only entries the caller can actually back with real
 * data — never a fabricated "Shipped" row. Machines online lives in the app
 * bar only.
 */
import type { ReactNode } from "react";
import { formatElapsedClock } from "@/shared/lib/dateUtils";
import { Nixie } from "./Nixie";

export interface ReadoutRailProps {
  /** Tool-activity sparkline, shown first. */
  activity?: ReactNode;
  /** Elapsed seconds for the running turn, or the most recently finished
   * turn's duration when idle. `null` omits the "Turn" entry — no elapsed
   * time is known. */
  turnSeconds: number | null;
  turnLive: boolean;
  /** Both required — the entry is omitted entirely if either is missing. */
  contextTokens: number | null;
  contextWindow: number | null;
  toolCallsThisTurn: number | null;
  toolCallsLive: boolean;
  /** The currently running tool row; omitted when nothing is running. */
  waitingOn: { toolName: string; label: string } | null;
}

/** Whole thousands: the readout is a narrow nixie strip, so "25k / 258k", not "25.2k / 258.4k". */
function formatReadoutTokens(n: number): string {
  if (n >= 1000) return `${Math.round(n / 1000)}k`;
  return String(Math.round(n));
}

export function ReadoutRail({
  activity = null,
  turnSeconds,
  turnLive,
  contextTokens,
  contextWindow,
  toolCallsThisTurn,
  toolCallsLive,
  waitingOn,
}: ReadoutRailProps) {
  const hasContext = contextTokens != null && contextWindow != null && contextWindow > 0;

  return (
    <div className="instrument-readout-rail" data-testid="session-readout-rail">
      {activity ? (
        <div className="instrument-readout" data-testid="readout-activity">
          <span className="instrument-readout__key">Activity, last 30 min</span>
          {activity}
        </div>
      ) : null}
      {turnSeconds != null ? (
        <div className="instrument-readout" data-testid="readout-turn">
          <span className="instrument-readout__key">Turn</span>
          <Nixie
            value={formatElapsedClock(turnSeconds)}
            dim={!turnLive}
            flickerOnChange={false}
          />
        </div>
      ) : null}

      {hasContext ? (
        <div className="instrument-readout" data-testid="readout-context">
          <span className="instrument-readout__key">Context</span>
          <Nixie
            value={`${formatReadoutTokens(contextTokens as number)} / ${formatReadoutTokens(contextWindow as number)}`}
            dim
          />
          <div className="instrument-readout__bar">
            <span
              className="instrument-readout__bar-fill"
              style={{
                width: `${Math.max(
                  0,
                  Math.min(100, Math.round(((contextTokens as number) / (contextWindow as number)) * 100)),
                )}%`,
              }}
            />
          </div>
        </div>
      ) : null}

      {toolCallsThisTurn != null ? (
        <div className="instrument-readout" data-testid="readout-tool-calls">
          <span className="instrument-readout__key">Tool calls this turn</span>
          <Nixie value={toolCallsThisTurn} dim={!toolCallsLive} />
        </div>
      ) : null}

      {waitingOn ? (
        <div className="instrument-readout" data-testid="readout-waiting-on">
          <span className="instrument-readout__key">Waiting on</span>
          {/* The capsule carries the short tool name only — a 60+ char
              label would otherwise grow to dominate the rail (the rail shows only entries the API serves,
              and nothing that crowds the capsule). The full label sits underneath as
              plain muted text, clamped to two lines, with the untruncated
              text still reachable via title. */}
          <Nixie value={waitingOn.toolName} dim />
          <span className="instrument-readout__waiting-label" title={waitingOn.label}>
            {waitingOn.label}
          </span>
        </div>
      ) : null}

    </div>
  );
}
