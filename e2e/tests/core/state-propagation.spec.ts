/**
 * Core twin of the hosted state-propagation gate (tests/live/state-propagation.spec.ts):
 * the same helper against the local stack, so CI's Core E2E lane proves the
 * logic the release gate runs on the QA instance.
 */
import { test } from "../fixtures";
import { FAST_RAIL_CLOCK_TICK_MS, runStatePropagationCase } from "../helpers/state-propagation";

test.describe("State propagation to the session rail", () => {
  test("a closed Helm run leaves Live now within 2 s, pushed", async ({ page, request }, testInfo) => {
    test.setTimeout(60_000);
    const measurement = await runStatePropagationCase("leave_live_now", {
      page,
      clients: { machine: request, reader: request },
    });
    testInfo.annotations.push({ type: "leave_live_now", description: JSON.stringify(measurement) });
  });

  test("an unselected working row keeps its flame while reports keep coming", async ({
    page,
    request,
  }, testInfo) => {
    const measurement = await runStatePropagationCase("flame_stays_lit", {
      page,
      railClockTickMs: FAST_RAIL_CLOCK_TICK_MS,
      clients: { machine: request, reader: request },
    });
    testInfo.annotations.push({ type: "flame_stays_lit", description: JSON.stringify(measurement) });
  });
});
