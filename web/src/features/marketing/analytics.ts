import { useEffect } from "react";
import type { AppConfig } from "@/shared/lib/config";

type UmamiLike = {
  track?: (eventName: string, eventData?: Record<string, string | number | boolean | null>) => void;
};

declare global {
  interface Window {
    umami?: UmamiLike;
    longhouseTraffic?: (type: string, payload: object) => { tag: string };
  }
}

type AnalyticsConfig = Pick<AppConfig, "umamiWebsiteId" | "umamiScriptSrc" | "umamiDomains" | "umamiTag">;

export function loadPublicAnalytics(config: AnalyticsConfig) {
  const { umamiWebsiteId, umamiScriptSrc, umamiDomains, umamiTag } = config;
  if (!umamiWebsiteId || !umamiScriptSrc) return;

  // Account pages serve the same tagger. Fetch both in parallel but execute
  // in order so even the first automatic pageview has the right tag.
  const traffic = document.createElement("script");
  traffic.async = false;
  traffic.src = "/static/traffic.js";
  const tracker = document.createElement("script");
  tracker.async = false;
  tracker.src = umamiScriptSrc;
  tracker.dataset.websiteId = umamiWebsiteId;
  tracker.dataset.beforeSend = "longhouseTraffic";
  tracker.dataset.performance = "true";
  if (umamiDomains) tracker.dataset.domains = umamiDomains;
  if (umamiTag) tracker.dataset.tag = umamiTag;

  tracker.addEventListener("load", () => {
    // Never replay internal visits or sessions without a classification.
    if (window.longhouseTraffic?.("event", {}).tag !== "public") return;
    const recorder = document.createElement("script");
    recorder.src = umamiScriptSrc.replace("script.js", "recorder.js");
    recorder.dataset.websiteId = umamiWebsiteId;
    recorder.dataset.sampleRate = "1";
    recorder.dataset.maskLevel = "moderate";
    recorder.dataset.maxDuration = "1800000";
    document.head.appendChild(recorder);
  }, { once: true });
  document.head.append(traffic, tracker);
}

export type AcquisitionEventProps = Record<string, string | number | boolean | null | undefined>;

export function trackAcquisitionEvent(eventName: string, props: AcquisitionEventProps = {}): void {
  if (typeof window === "undefined") return;

  const cleaned: Record<string, string | number | boolean | null> = {};
  for (const [key, value] of Object.entries(props)) {
    if (value !== undefined) cleaned[key] = value;
  }

  try {
    window.umami?.track?.(eventName, cleaned);
  } catch {
    // Analytics must never interfere with the product funnel.
  }
}

// First-touch attribution for hosted signup. The public site sets this cookie on
// the first page a visitor loads; the control plane reads it at signup on the
// same host (longhouse.ai). Its name and JSON shape are a contract with the
// control plane: change neither without changing the reader.
export const FIRST_TOUCH_COOKIE = "lh_first_touch";
const FIRST_TOUCH_MAX_AGE_SEC = 90 * 24 * 60 * 60;
const FIRST_TOUCH_MAX_COOKIE_BYTES = 1000;
const UTM_KEYS = ["utm_source", "utm_medium", "utm_campaign", "utm_content"] as const;

export type FirstTouch = {
  ref: string;
  utm_source: string;
  utm_medium: string;
  utm_campaign: string;
  utm_content: string;
  path: string;
  ts: string;
};

type FirstTouchEnv = {
  cookie: string;
  referrer: string;
  location: Pick<Location, "pathname" | "search" | "protocol">;
  now: Date;
};

function referrerHostPath(referrer: string): string {
  if (!referrer) return "";
  try {
    const url = new URL(referrer);
    return `${url.host}${url.pathname}`;
  } catch {
    return "";
  }
}

function hasCookie(cookieHeader: string, name: string): boolean {
  return cookieHeader.split(";").some((part) => part.trim().startsWith(`${name}=`));
}

/** The Set-Cookie string to write, or null when the visitor already has one. */
export function buildFirstTouchCookie(env: FirstTouchEnv): string | null {
  if (hasCookie(env.cookie, FIRST_TOUCH_COOKIE)) return null;

  const params = new URLSearchParams(env.location.search);
  const full: FirstTouch = {
    ref: referrerHostPath(env.referrer),
    utm_source: params.get("utm_source") ?? "",
    utm_medium: params.get("utm_medium") ?? "",
    utm_campaign: params.get("utm_campaign") ?? "",
    utm_content: params.get("utm_content") ?? "",
    path: env.location.pathname,
    ts: env.now.toISOString(),
  };
  const attributes = `; Path=/; Max-Age=${FIRST_TOUCH_MAX_AGE_SEC}; SameSite=Lax${
    env.location.protocol === "https:" ? "; Secure" : ""
  }`;

  // Long referrers or campaign values are cut, never dropped, until the whole
  // cookie fits in 1 KB.
  for (const limit of [300, 150, 80, 40, 20, 0]) {
    const value: FirstTouch = { ...full };
    for (const key of ["ref", "path", ...UTM_KEYS] as const) {
      value[key] = value[key].slice(0, limit);
    }
    const cookie = `${FIRST_TOUCH_COOKIE}=${encodeURIComponent(JSON.stringify(value))}${attributes}`;
    if (cookie.length <= FIRST_TOUCH_MAX_COOKIE_BYTES) return cookie;
  }
  return null;
}

export function recordFirstTouch(): void {
  if (typeof document === "undefined" || typeof window === "undefined") return;
  try {
    const cookie = buildFirstTouchCookie({
      cookie: document.cookie,
      referrer: document.referrer,
      location: window.location,
      now: new Date(),
    });
    if (cookie) document.cookie = cookie;
  } catch {
    // Attribution must never interfere with the page.
  }
}

// A deep link can land halfway down the page. Count the actual sections seen,
// once each, without inferring that someone read the ones above them.
const landingSections = new Map([
  ["sessions", "archive_view"],
  ["execution", "setup_steps_view"],
  ["steer-playground", "demo_view"],
  ["providers", "providers_view"],
  ["pricing", "hosting_view"],
]);

export function observeLandingSections() {
  if (typeof IntersectionObserver === "undefined") return;
  const observer = new IntersectionObserver((entries) => {
    for (const entry of entries) {
      const event = landingSections.get(entry.target.id);
      if (event && entry.isIntersecting && document.visibilityState === "visible" && window.umami?.track) {
        trackAcquisitionEvent(event);
        observer.unobserve(entry.target);
      }
    }
  }, { rootMargin: "0px 0px -15% 0px" });

  const observe = () => {
    if (document.visibilityState !== "visible" || !window.umami?.track) return;
    for (const id of landingSections.keys()) {
      const section = document.getElementById(id);
      if (section) observer.observe(section);
    }
    document.removeEventListener("visibilitychange", observe);
  };
  const tracker = document.querySelector("script[data-website-id]");
  tracker?.addEventListener("load", observe, { once: true });
  document.addEventListener("visibilitychange", observe);
  observe();
  return () => {
    tracker?.removeEventListener("load", observe);
    document.removeEventListener("visibilitychange", observe);
    observer.disconnect();
  };
}

export function useLandingAnalytics(enabled: boolean) {
  useEffect(() => enabled ? observeLandingSections() : undefined, [enabled]);
}
