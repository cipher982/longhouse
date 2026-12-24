// Claims crossing the wire require an explicit offset. Legacy SQLite
// timestamps are accepted only at the parseUTC compatibility boundary.
export function instantMs(value: string | null | undefined): number {
  if (!value || !/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/.test(value)) return NaN;
  const ms = Date.parse(value);
  if (!Number.isFinite(ms)) return NaN;
  // Date.parse normalizes impossible dates like Feb 30.
  const day = new Date(value.slice(0, 10) + "T00:00:00Z");
  return day.getUTCDate() === Number(value.slice(8, 10)) && Number(value.slice(11, 13)) < 24 ? ms : NaN;
}

// A fresh HTTP Date is second resolution. Account for up to a second
// of rounding and the full request latency. Never extend a cached lease
// by measuring its lifetime again on receipt.
let skewMs = 0;
export function observeServerDate(header: string | null, requestMs: number, now = Date.now()): void {
  const server = header ? Date.parse(header) : NaN;
  if (!Number.isFinite(server) || requestMs < 0 || requestMs > 2_000) return;
  const delta = server - now;
  skewMs = Math.abs(delta) > 3_000 ? delta + 1_000 + requestMs : 0;
}

export function serverTimeMs(nowMs: number): number {
  return nowMs + skewMs;
}

export function localDeadlineMs(value: string | null | undefined): number {
  return instantMs(value) - skewMs;
}

/**
 * Parse a datetime string as UTC.
 *
 * The backend (SQLite) stores naive datetimes that are actually UTC but
 * serializes them without a "Z" suffix. JavaScript's `new Date()` treats
 * strings without timezone info as local time, which shifts timestamps
 * incorrectly. This helper appends "Z" when no timezone indicator is present.
 */
export function parseUTC(dateStr: string): Date {
  if (!dateStr.endsWith("Z") && !dateStr.includes("+") && !dateStr.includes("-", 10)) {
    return new Date(dateStr + "Z");
  }
  return new Date(dateStr);
}

export function formatRelativeTime(
  dateStr: string,
  nowMs: number = Date.now(),
): string {
  const date = parseUTC(dateStr);
  const diffMs = serverTimeMs(nowMs) - date.getTime();
  const diffMins = Math.floor(diffMs / 60000);
  const diffHours = Math.floor(diffMs / 3600000);
  const diffDays = Math.floor(diffMs / 86400000);

  if (diffMins < 1) return "Just now";
  if (diffMins < 60) return `${diffMins}m ago`;
  if (diffHours < 24) return `${diffHours}h ago`;
  if (diffDays < 30) return `${diffDays}d ago`;
  return date.toLocaleDateString(undefined, { month: "short", day: "numeric" });
}

/** Composer and readout timer: "35:37" (mm:ss), "1:05:12" past an hour. */
export function formatElapsedClock(totalSeconds: number): string {
  const s = Math.max(0, Math.floor(totalSeconds));
  const hours = Math.floor(s / 3_600);
  const minutes = Math.floor((s % 3_600) / 60);
  const seconds = s % 60;
  const ss = String(seconds).padStart(2, "0");
  if (hours > 0) {
    return `${hours}:${String(minutes).padStart(2, "0")}:${ss}`;
  }
  return `${minutes}:${ss}`;
}
