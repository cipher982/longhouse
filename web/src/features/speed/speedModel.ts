/** Shaping /api/speed for the /speed page: formatting, tiles, waterfall bars, the route table. */

import type { SpeedExemplar, SpeedHop, SpeedRoute, SpeedSloResult } from "@/shared/api/speed";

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
    value: formatMs(slo.value_ms),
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
  diagnostic: boolean;
  p50: string;
  p95: string;
  /** Percent of the widest p95 on the chart. */
  p50Pct: number;
  p95Pct: number;
  hasData: boolean;
  samples: string | null;
}

/**
 * Each hop is one horizontal bar: the p50 segment, then the p95 extension.
 * Bars share one scale (the largest p95), so hops compare at a glance. Hop
 * percentiles do not add up to an end-to-end percentile; the bars are not
 * stacked across hops.
 */
export function waterfallBars(hops: SpeedHop[]): WaterfallBar[] {
  const scale = Math.max(1, ...hops.map((hop) => hop.p95_ms ?? hop.p50_ms ?? 0));
  return hops.map((hop) => {
    const p50 = hop.p50_ms ?? null;
    const p95 = hop.p95_ms ?? null;
    return {
      hop: hop.hop,
      title: hop.title,
      source: hop.source,
      diagnostic: hop.diagnostic ?? false,
      p50: formatMs(p50),
      p95: formatMs(p95),
      p50Pct: p50 === null ? 0 : Math.min(100, (p50 / scale) * 100),
      p95Pct: p95 === null ? 0 : Math.min(100, (Math.max(p95, p50 ?? 0) / scale) * 100),
      hasData: p95 !== null || p50 !== null,
      samples: hop.n === null || hop.n === undefined ? null : `n ${formatCount(hop.n)}`,
    };
  });
}

export type RouteSort = "volume" | "p95";

export function sortRoutes(routes: SpeedRoute[], sort: RouteSort, limit = 25): SpeedRoute[] {
  const sorted = [...routes].sort((a, b) =>
    sort === "p95" ? (b.p95_ms ?? -1) - (a.p95_ms ?? -1) || b.n - a.n : b.n - a.n || (b.p95_ms ?? -1) - (a.p95_ms ?? -1),
  );
  return sorted.slice(0, limit);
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

export function formatVital(value: number | null | undefined, unit: "ms" | "score"): string {
  if (value === null || value === undefined) return "–";
  return unit === "score" ? value.toFixed(3) : formatMs(value);
}
