import { afterEach, describe, expect, it, vi } from "vitest";
import { FIRST_TOUCH_COOKIE, buildFirstTouchCookie, recordFirstTouch } from "../analytics";

const NOW = new Date("2026-12-11T15:04:05.000Z");

function env(overrides: Partial<Parameters<typeof buildFirstTouchCookie>[0]> = {}) {
  return {
    cookie: "",
    referrer: "https://news.ycombinator.com/item?id=1",
    location: { pathname: "/docs/quickstart", search: "?utm_source=hn&utm_medium=post&utm_campaign=launch&utm_content=top", protocol: "https:" },
    now: NOW,
    ...overrides,
  };
}

function parse(cookie: string) {
  const [pair, ...attributes] = cookie.split("; ");
  const eq = pair.indexOf("=");
  return {
    name: pair.slice(0, eq),
    value: JSON.parse(decodeURIComponent(pair.slice(eq + 1))),
    attributes,
  };
}

describe("first-touch cookie", () => {
  it("records referrer host and path, the four utm values, the landing path and the time", () => {
    const cookie = buildFirstTouchCookie(env());
    expect(cookie).not.toBeNull();
    const parsed = parse(cookie!);

    expect(parsed.name).toBe("lh_first_touch");
    expect(parsed.value).toEqual({
      ref: "news.ycombinator.com/item",
      utm_source: "hn",
      utm_medium: "post",
      utm_campaign: "launch",
      utm_content: "top",
      path: "/docs/quickstart",
      ts: "2026-12-11T15:04:05.000Z",
    });
    expect(parsed.attributes).toEqual(["Path=/", "Max-Age=7776000", "SameSite=Lax", "Secure"]);
  });

  it("uses empty strings when there is no referrer or campaign, and drops Secure on http", () => {
    const parsed = parse(
      buildFirstTouchCookie(env({ referrer: "", location: { pathname: "/", search: "", protocol: "http:" } }))!,
    );
    expect(parsed.value).toEqual({
      ref: "",
      utm_source: "",
      utm_medium: "",
      utm_campaign: "",
      utm_content: "",
      path: "/",
      ts: NOW.toISOString(),
    });
    expect(parsed.attributes).not.toContain("Secure");
  });

  it("never overwrites an existing first touch", () => {
    expect(buildFirstTouchCookie(env({ cookie: `other=1; ${FIRST_TOUCH_COOKIE}=%7B%7D` }))).toBeNull();
    expect(buildFirstTouchCookie(env({ cookie: "x_lh_first_touch=1" }))).not.toBeNull();
  });

  it.each(["__Host-lh_owner=1", "__Host-lh_check=qa", "__Host-lh_check=ci"])(
    "keeps internal visits out of attribution with %s",
    (cookie) => expect(buildFirstTouchCookie(env({ cookie }))).toBeNull(),
  );

  it.each(["utm_source=qa", "utm_source=ci", "utm_campaign=qa_phone", "utm_campaign=ci_smoke"])(
    "skips the very first test page before the shared script runs for %s",
    (tag) => {
      const location = { ...env().location, search: "?" + tag };
      expect(buildFirstTouchCookie(env({ location }))).toBeNull();
    },
  );

  it.each(["gclid", "gbraid", "wbraid"])("replaces stale QA attribution and drops the raw %s", (key) => {
    const cookie = FIRST_TOUCH_COOKIE + "=" + encodeURIComponent(JSON.stringify({ utm_campaign: "qa_mobile" }));
    const location = { ...env().location, search: "?utm_source=google&" + key + "=private" };
    const result = buildFirstTouchCookie(env({ cookie, location }))!;
    expect(parse(result).value).toMatchObject({ google_click: "1", utm_source: "google" });
    expect(result).not.toContain("private");
    expect(buildFirstTouchCookie(env({ cookie: result.split(";")[0] }))).toBeNull();
    location.search = "?" + key + "=%20";
    expect(parse(buildFirstTouchCookie(env({ location }))!).value.google_click).toBeUndefined();
  });

  it("stays under 1 KB with huge or non-ASCII values", () => {
    const long = "ü".repeat(2000);
    const cookie = buildFirstTouchCookie(
      env({
        referrer: `https://example.com/${"a".repeat(3000)}`,
        location: { pathname: `/${long}`, search: `?utm_source=${long}&utm_campaign=${long}`, protocol: "https:" },
      }),
    )!;
    expect(new TextEncoder().encode(cookie).length).toBeLessThan(1024);
    expect(parse(cookie).value.ref.startsWith("example.com/aaa")).toBe(true);
  });

  describe("recordFirstTouch", () => {
    afterEach(() => {
      vi.unstubAllGlobals();
      document.cookie = `${FIRST_TOUCH_COOKIE}=; Path=/; Max-Age=0`;
    });

    it.each(["HeadlessChrome/1", "AdsBot-Google", "Googlebot/2", "bingbot/2"])("skips %s", (userAgent) => {
      vi.stubGlobal("navigator", { userAgent, webdriver: false });
      recordFirstTouch();
      expect(document.cookie).not.toContain(FIRST_TOUCH_COOKIE + "=");
    });

    it("writes the cookie once and keeps the first value", () => {
      recordFirstTouch();
      const first = document.cookie;
      expect(first).toContain(`${FIRST_TOUCH_COOKIE}=`);

      recordFirstTouch();
      expect(document.cookie).toBe(first);
    });
  });
});
