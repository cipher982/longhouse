import { describe, expect, it } from "vitest";
import {
  catalogRpcRows,
  exemplarRows,
  formatMs,
  formatPercentile,
  formatSeconds,
  formatSpan,
  formatVital,
  sloTiles,
  sortRoutes,
  waterfallBars,
  waterfallScale,
} from "../speedModel";
import { SPEED_FIXTURE } from "./speedFixture";

describe("speedModel", () => {
  it("formats milliseconds, totals and spans at a precision that fits the scale", () => {
    expect(formatMs(null)).toBe("–");
    expect(formatMs(0.42)).toBe("0.4 ms");
    expect(formatMs(18.2)).toBe("18 ms");
    expect(formatMs(310.4)).toBe("310 ms");
    expect(formatMs(1400)).toBe("1.4 s");
    expect(formatMs(42_000)).toBe("42 s");
    expect(formatVital(0.0812, "score")).toBe("0.081");
    expect(formatSeconds(7155.6)).toBe("2.0 h");
    expect(formatSeconds(581.1)).toBe("10 min");
    expect(formatSeconds(9.2)).toBe("9.2 s");
    expect(formatSpan(902)).toBe("15 h 2 min");
    expect(formatSpan(60)).toBe("1 h");
  });

  it("shows the sample count where a percentile has too few samples to mean anything", () => {
    expect(formatPercentile(null, 3)).toBe("n 3");
    expect(formatPercentile(null, 0)).toBe("–");
    expect(formatPercentile(917, 3)).toBe("917 ms");
    const lcp = SPEED_FIXTURE.web_vitals.find((vital) => vital.name === "LCP")!;
    expect(formatVital(lcp.p95, lcp.unit, lcp.n)).toBe(`n ${lcp.n}`);
  });

  it("turns SLO results into tiles that say pass, over target or too few samples", () => {
    const tiles = sloTiles(SPEED_FIXTURE.slos);
    const byId = Object.fromEntries(tiles.map((tile) => [tile.id, tile]));
    expect(byId.state_push).toMatchObject({ tone: "fail", statusLabel: "Over target", value: "803 ms", target: "250 ms", percentile: "p95" });
    expect(byId.hot_api).toMatchObject({ title: "Interactive API", tone: "fail" });
    expect(byId.catalog_queue_wait).toMatchObject({ tone: "pass", samples: "n 167k" });
    // Nineteen samples: no p95, the count instead.
    expect(byId.timeline_first_page).toMatchObject({ tone: "no_data", statusLabel: "Under 20 samples", value: "n 19" });
    expect(byId.durable_ack.diagnostic).toBe(true);
  });

  it("puts both paths on one scale, the widest p95 at 100%", () => {
    const scale = waterfallScale([...SPEED_FIXTURE.write_path, ...SPEED_FIXTURE.read_path]);
    const write = waterfallBars(SPEED_FIXTURE.write_path, scale);
    const read = waterfallBars(SPEED_FIXTURE.read_path, scale);
    const paint = read.find((bar) => bar.hop === "server_paint")!;
    expect(paint.p95Pct).toBe(100);
    const queue = write.find((bar) => bar.hop === "catalog_queue")!;
    expect(queue.p95Pct).toBeLessThan(1);
    const ship = write.find((bar) => bar.hop === "machine_ship")!;
    expect(ship).toMatchObject({ samples: null, note: "worst of 1 machine, last hour" });
    expect(write.find((bar) => bar.hop === "ingest_age")!.diagnostic).toBe(true);
  });

  it("sorts routes by volume, p95 or total time", () => {
    const machine = SPEED_FIXTURE.route_groups.find((group) => group.id === "other")!.routes;
    expect(sortRoutes(machine, "volume")[0].route).toBe("/api/agents/sessions/{session_id}/events");
    expect(sortRoutes(machine, "time")[0].route).toBe("/api/agents/sessions/{session_id}/events");
    expect(sortRoutes(machine, "p95")[0].route).toBe("/api/agents/storage/v2/envelopes");
    expect(sortRoutes(machine, "volume", 2)).toHaveLength(2);
  });

  it("ranks catalog methods by time and marks the timeline read", () => {
    const rows = catalogRpcRows(SPEED_FIXTURE.catalog_rpcs.methods);
    expect(rows[0]).toMatchObject({ method: "storage.session.title.candidates.v2", time: "2.0 h", readPath: false });
    expect(rows.find((row) => row.readPath)?.method).toBe("session.timeline.list.v2");
  });

  it("links session exemplars to the session and names what was slow", () => {
    const rows = exemplarRows(SPEED_FIXTURE.exemplars);
    expect(rows[0]).toMatchObject({
      what: "GET /api/agents/sessions/{session_id}/archive-bundle",
      value: "23 s",
      href: "/timeline/11111111-1111-4111-8111-111111111111",
      refLabel: "11111111",
    });
    expect(rows[1].what).toBe("push, timeline");
  });
});
