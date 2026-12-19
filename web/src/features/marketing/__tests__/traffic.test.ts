import { afterEach, expect, it } from "vitest";
import { loadPublicAnalytics } from "../analytics";

const config = {
  umamiWebsiteId: "site",
  umamiDomains: "example.org",
  umamiScriptSrc: "https://metrics.example.org/script.js",
  umamiTag: "prod",
};

const scripts = () => [...document.head.querySelectorAll<HTMLScriptElement>(
  "script[data-website-id='site'], script[src='/static/traffic.js']",
)];

afterEach(() => {
  delete window.longhouseTraffic;
  scripts().forEach(script => script.remove());
});

it("does not load tracking scripts without a configured collector", () => {
  loadPublicAnalytics({ ...config, umamiScriptSrc: "" });
  expect(scripts()).toHaveLength(0);
});

it.each(["owner", "qa", "ci", undefined, "public"])("labels the first view before loading replay for %s", tag => {
  loadPublicAnalytics(config);
  const [traffic, tracker] = scripts();
  expect(traffic.getAttribute("src")).toBe("/static/traffic.js");
  expect(traffic.async).toBe(false);
  expect(tracker.async).toBe(false);
  expect(tracker.dataset.beforeSend).toBe("longhouseTraffic");
  expect(tracker.dataset.domains).toBe("example.org");
  expect(tracker.dataset.tag).toBe("prod");
  if (tag) window.longhouseTraffic = () => ({ tag });
  tracker.dispatchEvent(new Event("load"));
  expect(scripts().some(script => script.src.endsWith("recorder.js"))).toBe(tag === "public");
});
