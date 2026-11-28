/**
 * Hosted state-propagation gate (Hosted Live QA, run by scripts/qa/qa-live.sh
 * after qa-live.spec.ts): on the QA instance, with the run's own device token,
 * a closed Helm run leaves the rail's Live now within 2 s and an unselected
 * working row keeps its flame, both by push. The core twin
 * (tests/core/state-propagation.spec.ts) runs the same helper against the
 * local stack.
 *
 * The row under test is a human Helm session (the rail never lists test or
 * automation sessions), so it is visible on the QA instance's timeline until
 * the case retires it (hidden and archived) in `finally`.
 */
import { test } from "./fixtures";
import { runStatePropagationCase } from "../helpers/state-propagation";

test.describe("State propagation to the session rail (hosted)", () => {
  test("a closed Helm run leaves Live now within 2 s, pushed", async ({
    context,
    agentsRequest,
  }, testInfo) => {
    test.setTimeout(90_000);
    const page = await context.newPage();
    const measurement = await runStatePropagationCase("leave_live_now", {
      page,
      clients: { machine: agentsRequest, reader: context.request },
    });
    testInfo.annotations.push({ type: "leave_live_now", description: JSON.stringify(measurement) });
  });

  test("an unselected working row keeps its flame while reports keep coming", async ({
    context,
    agentsRequest,
  }, testInfo) => {
    // Up to ~80 s: the observation runs past the rail's next minute tick.
    test.setTimeout(150_000);
    const page = await context.newPage();
    const measurement = await runStatePropagationCase("flame_stays_lit", {
      page,
      clients: { machine: agentsRequest, reader: context.request },
    });
    testInfo.annotations.push({ type: "flame_stays_lit", description: JSON.stringify(measurement) });
  });
});
