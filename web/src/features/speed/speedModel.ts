/** Shaping /api/speed for the /speed page: formatting, tiles, path bars, the route and catalog tables. */

import type { SpeedCatalogRpc, SpeedExemplar, SpeedHop, SpeedRoute, SpeedSloResult } from "@/shared/api/speed";

export function formatMs(value: number | null | undefined): string {
  if (value === null || value === undefined || !Number.isFinite(value)) return "–";
  if (value >= 10_000) return `${(value / 1000).toFixed(0)} s`;
  if (value >= 1000) return `${(value / 1000).toFixed(1)} s`;
  if (value >= 100) return `${Math.round(value)} ms`;
  if (value >= 10) return `${value.toFixed(0)} ms`;
  return `${value.toFixed(1)} ms`;
}

export function formatCount(value: number): string {
  if (value >= 1_000_000) return `${(value / 1_000_000).toFixed(1)}M`;
  if (value >= 10_000) return `${Math.round(value / 1000)}k`;
  if (value >= 1000) return `${(value / 1000).toFixed(1)}k`;
  return String(value);
}

/**
 * A percentile cell. The server leaves a percentile empty until there are
 * enough samples for it (p95 needs 20); the cell then says how many there are
 * rather than showing a dash that reads as "nothing happened".
 */
export function formatPercentile(value: number | null | undefined, n: number | null | undefined): string {
  if (value !== null && value !== undefined && Number.isFinite(value)) return formatMs(value);
  return n ? `n ${formatCount(n)}` : "–";
}

/** Total time spent, in the largest unit that keeps it short. */
export function formatSeconds(value: number): string {
  if (value >= 3600) return `${(value / 3600).toFixed(1)} h`;
  if (value >= 100) return `${Math.round(value / 60)} min`;
  if (value >= 10) return `${Math.round(value)} s`;
  return `${value.toFixed(1)} s`;
}

/** "15 h 2 min" for a span of minutes. */
export function formatSpan(minutes: number): string {
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  if (hours >= 24) return `${(minutes / 1440).toFixed(1)} days`;
  return rest === 0 ? `${hours} h` : `${hours} h ${rest} min`;
}

export function formatRate(perMin: number): string {
  if (perMin === 0) return "0";
  return perMin < 0.1 ? "<0.1" : perMin.toFixed(1);
}

export type SloTone = "pass" | "fail" | "no_data";

export interface SloTile {
  id: string;
  title: string;
  description: string;
  tone: SloTone;
  statusLabel: string;
  value: string;
  target: string;
  /** p-label, for example "p95". */
  percentile: string;
  samples: string;
  diagnostic: boolean;
}

export function sloTiles(slos: SpeedSloResult[]): SloTile[] {
  return slos.map((slo) => ({
    id: slo.id,
    title: slo.title,
    description: slo.description,
    tone: slo.status,
    statusLabel: slo.status === "pass" ? "Pass" : slo.status === "fail" ? "Over target" : `Under ${slo.min_samples} samples`,
    value: formatPercentile(slo.value_ms, slo.n),
    target: formatMs(slo.target_ms),
    percentile: `p${slo.percentile}`,
    samples: `n ${formatCount(slo.n)}`,
    diagnostic: slo.diagnostic,
  }));
}

export interface WaterfallBar {
  hop: string;
  title: string;
  source: string;
  note: string | null;
  diagnostic: boolean;
  p50: string;
  p95: string;
  /** Percent of the chart's scale. */
  p50Pct: number;
  p95Pct: number;
  hasData: boolean;
  samples: string | null;
}

/** The widest p95 (or p50) across every hop given: one scale for the write and read paths. */
export function waterfallScale(hops: SpeedHop[]): number {
  return Math.max(1, ...hops.map((hop) => hop.p95_ms ?? hop.p50_ms ?? 0));
}

/**
 * Each hop is one horizontal bar: the p50 segment, then the p95 extension.
 * Bars share one scale, so hops compare at a glance. Hop percentiles do not
 * add up to an end-to-end percentile; the bars are not stacked across hops.
 */
export function waterfallBars(hops: SpeedHop[], scale = waterfallScale(hops)): WaterfallBar[] {
  return hops.map((hop) => {
    const p50 = hop.p50_ms ?? null;
    const p95 = hop.p95_ms ?? null;
    return {
      hop: hop.hop,
      title: hop.title,
      source: hop.source,
      note: hop.note ?? null,
      diagnostic: hop.diagnostic ?? false,
      p50: formatPercentile(p50, hop.n),
      p95: formatPercentile(p95, hop.n),
      p50Pct: p50 === null ? 0 : Math.min(100, (p50 / scale) * 100),
      p95Pct: p95 === null ? 0 : Math.min(100, (Math.max(p95, p50 ?? 0) / scale) * 100),
      hasData: p95 !== null || p50 !== null,
      samples: hop.n === null || hop.n === undefined ? null : `n ${formatCount(hop.n)}`,
    };
  });
}

export type RouteSort = "volume" | "p95" | "time";

export function sortRoutes(routes: SpeedRoute[], sort: RouteSort, limit = 25): SpeedRoute[] {
  const key = (route: SpeedRoute) => (sort === "p95" ? (route.p95_ms ?? -1) : sort === "time" ? route.total_s : route.n);
  return [...routes].sort((a, b) => key(b) - key(a) || b.n - a.n).slice(0, limit);
}

export interface CatalogRpcRow {
  method: string;
  readPath: boolean;
  rate: string;
  p50: string;
  p95: string;
  time: string;
  sharePct: number;
}

export function catalogRpcRows(methods: SpeedCatalogRpc[]): CatalogRpcRow[] {
  return methods.map((row) => ({
    method: row.method,
    readPath: row.read_path,
    rate: formatRate(row.rate_per_min),
    p50: formatPercentile(row.p50_ms, row.n),
    p95: formatPercentile(row.p95_ms, row.n),
    time: formatSeconds(row.total_s),
    sharePct: row.share_pct,
  }));
}

export interface ExemplarRow {
  key: string;
  what: string;
  value: string;
  href: string | null;
  refLabel: string;
  at: Date;
}

function describeExemplar(exemplar: SpeedExemplar): string {
  const labels = exemplar.labels ?? {};
  if (exemplar.metric === "http_request_seconds") return `${labels.method ?? ""} ${labels.route ?? ""}`.trim();
  if (exemplar.metric === "stream_push_seconds") return `push, ${labels.stream ?? "stream"}`;
  if (exemplar.metric === "timeline_paint_seconds") return `paint, ${labels.view ?? ""} (${labels.hop ?? ""})`;
  const rest = Object.entries(labels)
    .map(([key, value]) => `${key}=${value}`)
    .join(" ");
  return rest ? `${exemplar.metric} ${rest}` : exemplar.metric;
}

export function exemplarRows(exemplars: SpeedExemplar[]): ExemplarRow[] {
  return exemplars.map((exemplar, index) => ({
    key: `${exemplar.minute}-${exemplar.metric}-${exemplar.ref_id}-${index}`,
    what: describeExemplar(exemplar),
    value: formatMs(exemplar.value_ms),
    href: exemplar.ref_kind === "session" ? `/timeline/${encodeURIComponent(exemplar.ref_id)}` : null,
    refLabel: exemplar.ref_kind === "session" ? exemplar.ref_id.slice(0, 8) : `${exemplar.ref_kind} ${exemplar.ref_id}`,
    at: new Date(exemplar.minute * 1000),
  }));
}

export function formatVital(value: number | null | undefined, unit: "ms" | "score", n = 0): string {
  if (value === null || value === undefined) return n ? `n ${formatCount(n)}` : "–";
  return unit === "score" ? value.toFixed(3) : formatMs(value);
}
