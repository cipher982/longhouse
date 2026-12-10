/** The same turn on a bad day. Every tape must hold its rules under every fault that applies. */
import type { Step, Tape } from "./tape";

type Timed = Tape["steps"][number];

const mapIngest = (tape: Tape, change: (step: Extract<Step, { kind: "ingest" }>, index: number, at: number) => Timed[]): Timed[] => {
  let index = 0;
  return tape.steps
    .flatMap((timed) => (timed.step.kind === "ingest" ? change(timed.step, index++, timed.at) : [timed]))
    .sort((a, b) => a.at - b.at);
};

/**
 * The generated tapes a fault is played on; a fault not listed here plays on every tape. never_served adds coverage
 * only where the page has to show ingested rows it was never served: on the other tapes its run repeated the plain
 * one (every_state has no ingest step, one_message_turn already plays an unserved ingest, the dock and live-line tapes
 * barely depend on serving) and cost about 20 s each in CI. A recorded tape (--tape) and --every-tape play every
 * fault.
 */
export const FAULT_TAPES: Partial<Record<string, readonly string[]>> = {
  never_served: ["send_then_work", "commentary_between_calls", "thinking_then_tools", "reader_away", "failure_ends_turn"],
  restart: ["send_then_work", "thinking_then_tools"],
};

export const FAULTS: Record<string, (tape: Tape) => Tape> = {
  none: (tape) => tape,
  /** 2026-12-02: saved rows went to a render generation nobody was served. */
  never_served: (tape) => ({ ...tape, steps: mapIngest(tape, (step, _i, at) => [{ at, step: { ...step, served: false } }]) }),
  /** Commit lag seen on the same session: 8 to 58 s behind the provider. */
  late_rows: (tape) => ({ ...tape, steps: mapIngest(tape, (step, _i, at) => [{ at: at + 900, step }]) }),
  /** Rows commit in pairs, the second before the first. */
  reordered: (tape) => ({ ...tape, steps: mapIngest(tape, (step, i, at) => [{ at: i % 2 === 0 ? at + 220 : at, step }]) }),
  /** A resent batch: every commit arrives twice. */
  duplicate: (tape) => ({ ...tape, steps: mapIngest(tape, (step, _i, at) => [{ at, step }, { at: at + 90, step }]) }),
  /**
   * 2026-12-10, dogfood host: the host restarts for a deploy after the turn while the page holds older transcript pages
   * above the tail. The new runtime epoch invalidated the whole query cache, React Query refetched the paged
   * transcript from its oldest page and stopped there, and the reply the reader was looking at vanished.
   */
  restart: (tape) => {
    const end = tape.steps[tape.steps.length - 1].at;
    return { ...tape, pageSize: 12, steps: [...tape.steps, { at: end + 300, step: { kind: "restart" } as Step }] };
  },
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
