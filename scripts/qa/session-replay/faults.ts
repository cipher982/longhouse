/** The same turn on a bad day. Every tape must hold its rules under every fault that applies. */
import { makeEvent, projectionEvent } from "../../ui-fixtures/sessionDetailStress";
import { SESSION_ID } from "./states";
import { TAPE_EPOCH, type Item, type Step, type Tape } from "./tape";

type Timed = Tape["steps"][number];

let nextId = 800_000;
const message = (at: number | string, text: string): Item =>
  projectionEvent(makeEvent(nextId++, "assistant", typeof at === "string" ? at : new Date(TAPE_EPOCH + at).toISOString(), { content_text: text }), SESSION_ID);
const filler = (at: number, count: number, label: string): Item[] =>
  Array.from({ length: count }, (_, i) => message(at + i, `${label} ${i + 1}: the agent kept writing while the page was not reading.`));
const LONG = (n: number) =>
  Array.from({ length: n }, (_, i) => `Paragraph ${i + 1} of a long answer the reader has already scrolled past. It wraps over more than one line at the page width, so the row is tall.`).join("\n\n");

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
  settle_rewrite: ["failure_mid_turn"],
  flood: ["reader_away", "send_then_work"],
  evicted_call: ["thinking_then_tools"],
  reflow: ["reader_away"],
  rebuild: ["reader_away", "send_then_work"],
  rebuild_moved: ["reader_away"],
  refused_wake: ["failure_mid_turn"],
  one_row_flood: ["send_then_work"],
};

/**
 * The host rebuilds the session into a new render generation after the turn, while the reader is scrolled up with
 * older pages held above the tail (a parser revision bump re-renders every session; a host render replaces a laptop
 * render). Every row keeps its id. Then the agent replies again. The rows the reader holds must stay where they are,
 * once each, and the reply must land below them.
 */
const rebuildFault = (moved: boolean) => (tape: Tape): Tape => {
  const end = tape.steps[tape.steps.length - 1].at;
  return {
    ...tape,
    pageSize: 12,
    steps: [
      ...tape.steps,
      { at: end + 300, step: { kind: "rebuild", moved } },
      { at: end + 1_200, step: { kind: "ingest", items: [message(end + 1_200, "First reply after the rebuild, below the rows the reader holds.")] } },
    ],
  };
};

export const FAULTS: Record<string, (tape: Tape) => Tape> = {
  none: (tape) => tape,
  /** 2026-12-02: saved rows went to a render generation nobody was served. */
  never_served: (tape) => ({ ...tape, steps: mapIngest(tape, (step, _i, at) => [{ at, step: { ...step, served: false } }]) }),
  /** Commit lag seen on the same session: 8 to 58 s behind the provider. */
  late_rows: (tape) => ({ ...tape, steps: mapIngest(tape, (step, _i, at) => [{ at: at + 900, step }]) }),
  /** Rows commit in pairs, the second before the first. */
  reordered: (tape) => ({ ...tape, outOfOrder: true, steps: mapIngest(tape, (step, i, at) => [{ at: i % 2 === 0 ? at + 220 : at, step }]) }),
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
  /**
   * More rows than one tail read holds arrive between two reads (300 against the host's 200-row page; here 40
   * against 12) while the page holds older pages. A tail read then no longer overlapped the held pages, the page
   * started over from the fresh tail, and a reader scrolled up lost what they were reading.
   */
  flood: (tape) => {
    const end = tape.steps[tape.steps.length - 1].at;
    return { ...tape, pageSize: 12, steps: [...tape.steps, { at: end + 300, step: { kind: "ingest", items: filler(end + 300, 40, "Flood row") } }] };
  },
  /**
   * The first call runs while rows arrive in small batches, so each tail read slides it further up until it leaves
   * the tail window; then it finishes. The page kept the copy from when it slid out and showed a spinner until reload.
   */
  evicted_call: (tape) => {
    const steps = [...tape.steps];
    const callAt = steps.findIndex(({ step }) => step.kind === "ingest" && step.items.some((i) => i.event?.tool_call_state === "running"));
    const callId = callAt >= 0 && steps[callAt].step.kind === "ingest" ? steps[callAt].step.items.find((i) => i.event?.tool_call_state === "running")?.event?.tool_call_id : null;
    const doneAt = steps.findIndex(({ step }, i) => i > callAt && step.kind === "ingest" && step.items.some((it) => it.event?.tool_call_id === callId && it.event?.tool_call_state !== "running"));
    if (!callId || doneAt < 0) throw new Error(`evicted_call: ${tape.name} has no call that finishes`);
    const [done] = steps.splice(doneAt, 1);
    const end = steps[steps.length - 1].at;
    const batches = [0, 1, 2, 3].map((i) => ({ at: end + 300 + i * 400, step: { kind: "ingest", items: filler(end + 300 + i * 400, 5, `Batch ${i + 1} row`) } as Step }));
    return { ...tape, pageSize: 12, steps: [...steps, ...batches, { at: end + 2_000, step: done.step }] };
  },
  /**
   * A row above the reader changes height (a tool block replaced by a shorter one, a summary folding into its card)
   * while they read further down. Nothing held their place, so every row they were reading slid up.
   */
  reflow: (tape) => {
    const at = (i: number) => `2026-04-15T12:30:${String(i).padStart(2, "0")}Z`;
    const tall = message(at(0), LONG(8));
    // Rows enough below it that the reader, 900 px up from the bottom, has it well above the viewport, and few enough
    // that a delta read (the last 20 rows) carries its new copy.
    const below = Array.from({ length: 16 }, (_, i) => message(at(i + 1), LONG(3).replace("Paragraph", `Row ${i + 1}. Paragraph`)));
    const short = { ...tall, event: { ...tall.event!, content_text: "The long answer above, cut down to one line by a rewrite." } } as Item;
    return { ...tape, before: [...tape.before, tall, ...below], steps: [{ at: 150, step: { kind: "ingest", items: [short] } }, ...tape.steps] };
  },
  /**
   * 2026-12-11, dogfood host: a Claude settle pass reclassified rows the page held, so the host stopped serving them
   * and raised the transcript revision. Every delta read after that lacked those rows; the page took it for an older
   * read, kept what it held and stayed behind its own reads, and the rows the next commits pushed on the wake waited
   * on it for up to a minute (9 to 38 s seen). The hidden rows are bookkeeping the page never draws.
   */
  settle_rewrite: (tape) => {
    const end = tape.steps[tape.steps.length - 1].at;
    const at = (ms: number) => new Date(TAPE_EPOCH + ms).toISOString();
    const hidden = [0, 1].map((i) =>
      projectionEvent(makeEvent(nextId++, "system", at(end + 300 + i), { interaction_kind: "provider_reasoning", item: { kind: "reasoning", visibility: "full" }, content_text: "" } as never), SESSION_ID),
    );
    return {
      ...tape,
      revisions: true,
      steps: [
        ...tape.steps,
        { at: end + 300, step: { kind: "ingest", items: hidden } },
        { at: end + 700, step: { kind: "rewrite", hide: hidden.map((item) => item.event!.id) } },
        { at: end + 1_100, step: { kind: "ingest", items: [message(end + 1_100, "First reply after the settle pass, pushed on its wake.")] } },
        { at: end + 1_700, step: { kind: "ingest", items: [message(end + 1_700, "Second reply after the settle pass, pushed on its wake.")] } },
      ],
    };
  },
  /**
   * Review of de1f5b4ea, finding 1: two commits' wakes arrive out of order. The later one's rows wait for the
   * earlier one, whose rows hold a provisional call; once that lands, the waiting rows can no longer continue the
   * transcript (a read would place them differently). The page dropped them and stopped waiting without reading, so
   * the reply was not drawn until some later commit.
   */
  refused_wake: (tape) => {
    const end = tape.steps[tape.steps.length - 1].at;
    const at = (ms: number) => new Date(TAPE_EPOCH + ms).toISOString();
    const call = projectionEvent(
      makeEvent(nextId++, "assistant", at(end + 300), { tool_name: "Bash", tool_input_json: { command: "make check" }, tool_call_id: "call-refused-wake", tool_call_state: "running", item: { kind: "tool_start" } } as never),
      SESSION_ID,
    );
    return {
      ...tape,
      revisions: true,
      steps: [
        ...tape.steps,
        { at: end + 300, step: { kind: "ingest", items: [call], wakeDelayMs: 300 } },
        { at: end + 350, step: { kind: "ingest", items: [message(end + 350, "Reply whose wake overtook the provisional call before it.")] } },
      ],
    };
  },
  /**
   * Review of de1f5b4ea, finding 2: a new session whose page holds one row when more rows than one tail read arrive.
   * The join read forward from that row without keeping it, so what it read shared no row with the page and never
   * landed; every retry made the same reads, and the page stayed on its one row.
   */
  one_row_flood: (tape) => ({
    ...tape,
    fresh: true,
    pageSize: 12,
    before: [message(0, "The one row a new session's page holds.")],
    steps: [{ at: 300, step: { kind: "ingest", items: filler(300, 40, "Flood row") } }],
  }),
  /** A rebuild where every row kept its place: an old cursor reads on in the new generation. */
  rebuild: rebuildFault(false),
  /** A rebuild where no row kept its place (Cursor's store render renumbers positions): every old cursor gets 409. */
  rebuild_moved: rebuildFault(true),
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
