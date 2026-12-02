/** The same turn on a bad day. Every tape must hold its rules under every fault that applies. */
import type { Step, Tape } from "./tape";

type Timed = Tape["steps"][number];

const mapIngest = (tape: Tape, change: (step: Extract<Step, { kind: "ingest" }>, index: number, at: number) => Timed[]): Timed[] => {
  let index = 0;
  return tape.steps
    .flatMap((timed) => (timed.step.kind === "ingest" ? change(timed.step, index++, timed.at) : [timed]))
    .sort((a, b) => a.at - b.at);
};

export const FAULTS: Record<string, (tape: Tape) => Tape> = {
  none: (tape) => tape,
  /** david010 2026-12-02, session 2399655d: saved rows went to a render generation nobody was served. */
  never_served: (tape) => ({ ...tape, steps: mapIngest(tape, (step, _i, at) => [{ at, step: { ...step, served: false } }]) }),
  /** Commit lag seen on the same session: 8 to 58 s behind the provider. */
  late_rows: (tape) => ({ ...tape, steps: mapIngest(tape, (step, _i, at) => [{ at: at + 900, step }]) }),
  /** Rows commit in pairs, the second before the first. */
  reordered: (tape) => ({ ...tape, steps: mapIngest(tape, (step, i, at) => [{ at: i % 2 === 0 ? at + 220 : at, step }]) }),
  /** A resent batch: every commit arrives twice. */
  duplicate: (tape) => ({ ...tape, steps: mapIngest(tape, (step, _i, at) => [{ at, step }, { at: at + 90, step }]) }),
  /** The stream drops in the middle of the turn and comes back. */
  dropped_stream: (tape) => {
    const end = tape.steps[tape.steps.length - 1].at;
    return {
      ...tape,
      steps: [
        ...tape.steps,
        { at: end * 0.35, step: { kind: "drop-stream" } as Step },
        { at: end * 0.65, step: { kind: "reconnect" } as Step },
      ].sort((a, b) => a.at - b.at),
    };
  },
};
