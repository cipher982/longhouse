/**
 * Web vitals (LCP, INP, TTFB, CLS), reported once per page load.
 *
 * web-vitals hands over LCP, INP and CLS when the page is hidden; TTFB comes
 * early. Each metric is kept until the page is first hidden (or unloaded) and
 * then sent in one sendBeacon to /api/telemetry/web-vitals, which only
 * observes histograms. A metric already sent is not sent again, so a tab that
 * is hidden and shown repeatedly still reports one load.
 */

import { onCLS, onINP, onLCP, onTTFB, type Metric } from "web-vitals";
import { sendWebVitalsBeacon, type WebVitalSample } from "@/shared/api/telemetry";

type VitalName = WebVitalSample["name"];

const REPORTED: ReadonlySet<string> = new Set<VitalName>(["LCP", "INP", "TTFB", "CLS"]);

export function createWebVitalsReporter(send: typeof sendWebVitalsBeacon = sendWebVitalsBeacon) {
  const latest = new Map<VitalName, number>();
  const sent = new Set<VitalName>();

  function record(metric: Pick<Metric, "name" | "value">): void {
    if (!REPORTED.has(metric.name) || !Number.isFinite(metric.value) || metric.value < 0) return;
    const name = metric.name as VitalName;
    if (!sent.has(name)) latest.set(name, metric.value);
  }

  function flush(pathname: string): void {
    const vitals: WebVitalSample[] = [];
    for (const [name, value] of latest) {
      vitals.push({ name, value: name === "CLS" ? Math.round(value * 10_000) / 10_000 : Math.round(value) });
      sent.add(name);
    }
    latest.clear();
    if (vitals.length > 0) send({ page: pathname, vitals });
  }

  return { record, flush };
}

let started = false;

export function startWebVitalsReporting(): void {
  if (started || typeof window === "undefined") return;
  started = true;
  const reporter = createWebVitalsReporter();
  onTTFB(reporter.record);
  onLCP(reporter.record);
  onINP(reporter.record);
  onCLS(reporter.record);
  // Registered after web-vitals' own listeners, so its hidden-time reports
  // land in the reporter before this flush runs.
  const flush = () => reporter.flush(window.location.pathname);
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "hidden") flush();
  });
  window.addEventListener("pagehide", flush);
}
