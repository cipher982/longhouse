// Which rows say when they happened. A time on every row is noise, so one is
// drawn only where the clock has moved on since the row above.
import { escapeHtml } from "./escape";
import type { TranscriptItem } from "./types";

const MINUTE_MS = 60_000;
const DAY_MS = 86_400_000;
const LIST_STEP_MS = 5 * MINUTE_MS;

export interface ReaderClock {
  timeZone?: string;
  hourCycle?: "h12" | "h23";
}

type Label = (ms: number) => string;
let labels: { key: string; time: Label; weekday: Label; monthDay: Label; date: Label } | null = null;

/** Building a formatter costs far more than using one, and every streamed update stamps the page. */
function labelsFor({ timeZone, hourCycle }: ReaderClock) {
  const key = `${timeZone} ${hourCycle}`;
  if (labels?.key !== key) {
    const label = (options: Intl.DateTimeFormatOptions): Label => {
      const format = new Intl.DateTimeFormat(undefined, { ...options, timeZone });
      return (ms) => format.format(ms);
    };
    labels = {
      key,
      time: label({ hour: "numeric", minute: "2-digit", hourCycle }),
      weekday: label({ weekday: "short" }),
      monthDay: label({ month: "short", day: "numeric" }),
      date: label({ year: "numeric", month: "short", day: "numeric" }),
    };
  }
  return labels;
}

/**
 * Stamps a row that falls in a different five minutes than the row above, and
 * names the day where it changes. Steps go by the minute: they carry on from
 * their stack's time when it shows one, else the first step shows its own.
 */
export function stampTimes(items: TranscriptItem[], clock: ReaderClock, nowMs = Date.now()): TranscriptItem[] {
  const { time, weekday, monthDay, date } = labelsFor(clock);

  const dayName = (ms: number) => {
    const days = (nowMs - ms) / DAY_MS;
    return days < 6 ? weekday(ms) : days < 300 ? monthDay(ms) : date(ms);
  };

  // `day` and `above` belong to one list: a step past midnight, folded away, must not hide the next row's day.
  const stamp = (rows: TranscriptItem[], stepMs: number, day: string, above?: number): TranscriptItem[] =>
    rows.map((row) => {
      const { atMs, steps } = row;
      if (atMs === undefined) return row;
      const isDue = above === undefined || Math.floor(atMs / stepMs) !== Math.floor(above / stepMs);
      above = atMs;
      const stamped = { ...row };
      if (isDue) {
        const isSameDay = date(atMs) === day;
        stamped.time = isSameDay ? time(atMs) : `${dayName(atMs)} ${time(atMs)}`;
        day = date(atMs);
      }
      if (steps) stamped.steps = stamp(steps, MINUTE_MS, day, isDue ? atMs : undefined);
      return stamped;
    });

  return stamp(items, LIST_STEP_MS, date(nowMs));
}

export function rowTime({ time }: TranscriptItem): string {
  return time ? `<span class="row-time">${escapeHtml(time)}</span>` : "";
}
