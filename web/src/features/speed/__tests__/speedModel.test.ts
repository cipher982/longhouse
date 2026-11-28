import { describe, expect, it } from "vitest";
import { exemplarRows, formatMs, formatVital, sloTiles, sortRoutes, waterfallBars } from "../speedModel";
import { SPEED_FIXTURE } from "./speedFixture";

describe("speedModel", () => {
  it("formats milliseconds at a precision that fits the scale", () => {
    expect(formatMs(null)).toBe("–");
    expect(formatMs(0.42)).toBe("0.4 ms");
    expect(formatMs(18.2)).toBe("18 ms");
    expect(formatMs(310.4)).toBe("310 ms");
    expect(formatMs(1400)).toBe("1.4 s");
    expect(formatMs(42_000)).toBe("42 s");
    expect(formatVital(0.0812, "score")).toBe("0.081");
  });

  it("turns SLO results into tiles that say pass, over target or too few samples", () => {
    const tiles = sloTiles(SPEED_FIXTURE.slos);
    expect(tiles.map((tile) => [tile.id, tile.tone, tile.statusLabel])).toEqual([
      ["state_push", "fail", "Over target"],
      ["hot_api", "pass", "Pass"],
      ["durable_ack", "no_data", "Under 20 samples"],
    ]);
    expect(tiles[0]).toMatchObject({ value: "310 ms", target: "250 ms", percentile: "p95", samples: "n 412" });
    expect(tiles[1].samples).toBe("n 12k");
    expect(tiles[2].diagnostic).toBe(true);
  });

  it("puts every hop on one scale, the widest p95 at 100%", () => {
    const bars = waterfallBars(SPEED_FIXTURE.waterfall);
    const ingest = bars.find((bar) => bar.hop === "ingest_age")!;
    expect(ingest.p95Pct).toBe(100);
    expect(ingest.p50Pct).toBeCloseTo(22.5);
    expect(ingest.diagnostic).toBe(true);
    const queue = bars.find((bar) => bar.hop === "catalog_queue")!;
    expect(queue).toMatchObject({ hasData: false, p50Pct: 0, p95Pct: 0, samples: "n 0" });
  });

  it("sorts routes by volume or by p95", () => {
    expect(sortRoutes(SPEED_FIXTURE.routes, "volume").map((route) => route.route)[0]).toBe("/api/health");
    expect(sortRoutes(SPEED_FIXTURE.routes, "p95").map((route) => route.route)[0]).toBe("/api/timeline/sessions/{session_id}/workspace");
    expect(sortRoutes(SPEED_FIXTURE.routes, "volume", 2)).toHaveLength(2);
  });

  it("links session exemplars to the session and names what was slow", () => {
    const rows = exemplarRows(SPEED_FIXTURE.exemplars);
    expect(rows[0]).toMatchObject({
      what: "GET /api/timeline/sessions/{session_id}/workspace",
      value: "1.4 s",
      href: "/timeline/11111111-1111-4111-8111-111111111111",
      refLabel: "11111111",
    });
    expect(rows[1].what).toBe("push, timeline");
  });
});
