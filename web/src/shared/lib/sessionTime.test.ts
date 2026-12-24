import { describe, expect, it } from "vitest";
import { instantMs, localDeadlineMs, observeServerDate, serverTimeMs } from "./dateUtils";
import { formatTurnEndPresentation } from "@/shared/session/model/presentTranscript";

describe("session clocks", () => {
  it("keeps an instant stable across travel and the DST fold", () => {
    expect(instantMs("2026-12-24T12:17:48-06:00")).toBe(instantMs("2026-12-24T18:17:48Z"));
    expect(instantMs("2026-11-01T01:30:00-05:00") - instantMs("2026-11-01T01:30:00-04:00")).toBe(3600000);
    for (const date of ["2026-12-24T18:17:48", "bad", "2026-02-30T00:00:00Z"]) {
      expect(instantMs(date)).toBeNaN();
    }
    const render = (timeZone: string, hourCycle?: "h12" | "h23") => formatTurnEndPresentation({
      duration_ms: 0, ended_at: "2026-12-24T18:17:48Z", outcome: "completed",
      pending_background: {count: 1, summary: "1 command", kinds: {shell: 1}},
    }, {timeZone, hourCycle, locale: "en-US", now: new Date("2026-12-24T19:30:00Z")}).doneAt;
    expect(render("America/New_York")).toContain("1:17 PM");
    expect(render("America/Chicago")).toContain("12:17 PM");
    expect(render("America/New_York", "h23")).toContain("13:17");
  });

  it("calibrates a skewed device without renewing delayed responses", () => {
    const stamp = "2026-12-24T18:17:48Z";
    const server = instantMs(stamp);
    try {
      for (const skew of [-3600000, 3600000]) {
        observeServerDate(stamp, 50, server + skew);
        expect(localDeadlineMs(stamp)).toBeLessThanOrEqual(server + skew);
        expect(serverTimeMs(localDeadlineMs(stamp))).toBe(server);
        observeServerDate(stamp, 5000, server);
        expect(localDeadlineMs(stamp)).toBe(server + skew - 1050);
      }
    } finally {
      observeServerDate(stamp, 0, server);
    }
  });
});
