import { buildUrl, request } from "./base";

export interface ClientRenderBeaconItem {
  session_id: string | null;
  event_id: string | null;
  surface: string | null;
  render_kind: "event" | "state" | null;
  managed: boolean | null;
  latency_ms: number | null;
  emitted_at_ms: number | null;
  rendered_at_ms: number | null;
  clock_skew_ms: number | null;
  server_fanout_at_ms: number | null;
  client_received_at_ms: number | null;
  pubsub_seq: number | null;
  state_commit_seq: number | null;
  state_phase: string | null;
  state_observed_at_ms: number | null;
  webkit?: ClientRenderWebKitDiagnostics | null;
  observed_at: string | null;
  received_at: string | null;
}

export interface ClientRenderWebKitDiagnostics {
  stage?: string | null;
  payload_byte_size?: number | null;
  row_count?: number | null;
  latest_item_id?: string | null;
  payload_fingerprint?: string | null;
  render_duration_ms?: number | null;
  render_sequence?: number | null;
  js_failure_count?: number | null;
  should_stick_to_bottom?: boolean | null;
  web_view_loaded?: boolean | null;
  error_description?: string | null;
}

export interface RecentClientRenderBeaconsResponse {
  items: ClientRenderBeaconItem[];
}

interface FetchRecentClientRenderBeaconsOptions {
  sessionId?: string | null;
  eventId?: string | number | null;
  limit?: number;
}

export function fetchRecentClientRenderBeacons(
  options: FetchRecentClientRenderBeaconsOptions = {},
): Promise<RecentClientRenderBeaconsResponse> {
  const params = new URLSearchParams();
  if (options.sessionId) {
    params.set("session_id", options.sessionId);
  }
  if (options.eventId !== null && options.eventId !== undefined) {
    params.set("event_id", String(options.eventId));
  }
  params.set("limit", String(options.limit ?? 8));

  return request<RecentClientRenderBeaconsResponse>(
    `/telemetry/client-render/recent?${params.toString()}`,
    { method: "GET" },
  );
}

/**
 * Fire-and-forget POST for latency beacons. sendBeacon survives page unload;
 * fetch with keepalive is the fallback. Never throws, never retries.
 */
function postBeacon(path: string, payload: unknown): void {
  try {
    const url = buildUrl(path);
    const body = JSON.stringify(payload);
    if (typeof navigator !== "undefined" && typeof navigator.sendBeacon === "function") {
      if (navigator.sendBeacon(url, new Blob([body], { type: "application/json" }))) return;
    }
    void fetch(url, { method: "POST", body, keepalive: true, headers: { "Content-Type": "application/json" } }).catch(() => {});
  } catch {
    // Beacons are best-effort.
  }
}

declare global {
  interface Window {
    __FUNNEL_USAGE__?: boolean;
  }
}

export type UsageAction =
  | "setup_view" | "timeline_visible" | "command_copy" | "address_copy" | "mac_download" | "copy_failed"
  | "open_shadow" | "open_helm" | "open_console" | "open_unknown";

export function sendUsage(action: UsageAction): void {
  if (window.__FUNNEL_USAGE__ === true) postBeacon("/telemetry/usage", action);
}

export interface TimelinePaintSample {
  view: "rail" | "timeline";
  session_id: string | null;
  arrival_to_paint_ms: number;
  server_now_ms: number | null;
  painted_at_ms: number;
}

export function sendTimelinePaintBeacon(batch: {
  surface: "web";
  clock_skew_ms: number;
  samples: TimelinePaintSample[];
}): void {
  postBeacon("/telemetry/timeline-paint", batch);
}

export interface WebVitalSample {
  name: "LCP" | "INP" | "TTFB" | "CLS";
  value: number;
}

export function sendWebVitalsBeacon(batch: { page: string; vitals: WebVitalSample[] }): void {
  postBeacon("/telemetry/web-vitals", batch);
}
