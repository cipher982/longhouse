/**
 * State-propagation gate: does a state change reach an open rail by push?
 *
 * Shared by the core twin (tests/core/state-propagation.spec.ts, local stack)
 * and the hosted variant (tests/live/state-propagation.spec.ts, the QA
 * instance), so the core run proves the logic the release gate runs.
 *
 * Everything goes through the wire paths the Machine Agent uses with its
 * device token: register a Helm launch (POST /api/sessions/managed-local/
 * this-device), confirm it (launch-outcome), report hook phases and the
 * launcher's terminal event (POST /api/agents/runtime/events/batch). The page
 * shows a different session, so the row under test is an unselected rail row
 * that only the rail's own list (and its push stream) can change.
 */
import { randomUUID } from "crypto";
import type { APIRequestContext, Page } from "@playwright/test";
import { expect } from "@playwright/test";
import { ingestStorageV2Session } from "../storage-v2-fixtures";

/** Assertion budgets. A pushed change is sub-second; the rail's reconciliation
 * read is 120 s, so passing within these means the push carried it. */
export const LEAVE_LIVE_NOW_BUDGET_MS = 2_000;
export const APPEAR_IN_LIVE_NOW_BUDGET_MS = 10_000;
/** The server owns each hook report's activity window (15 s for a Claude
 * hook's thinking when this was written). The rail judges a claim against a
 * wall clock that ticks once a minute (useWallClock), so a stale claim goes
 * dark only at the first minute tick after it expires. The flame case reports
 * every ACTIVITY_REPORT_INTERVAL_MS for at least ACTIVITY_OBSERVATION_MS and
 * until that tick for its first report has passed: a rail that missed the
 * later reports goes dark inside the observation. */
export const ACTIVITY_REPORT_INTERVAL_MS = 5_000;
export const ACTIVITY_OBSERVATION_MS = 20_000;
const RAIL_CLOCK_TICK_MS = 60_000;
/** The local stack's rail clock: the same clock, ticking often enough that the case need not wait out a minute. */
export const FAST_RAIL_CLOCK_TICK_MS = 5_000;
const RAIL_CLOCK_TICK_MARGIN_MS = 1_500;

/** `machine` carries the device token (`X-Agents-Token`) for the Machine
 * Agent's routes; `reader` reads the owner's timeline routes. On the local
 * stack one context does both. */
export type GateClients = { machine: APIRequestContext; reader: APIRequestContext };

export type LiveHelmSession = {
  sessionId: string;
  runId: string;
  provider: "claude";
  deviceId: string | null;
  providerSessionId: string | null;
  title: string;
};

export type LeaveLiveNowMeasurement = {
  appear_ms: number;
  terminal_ack_ms: number;
  leave_ms: number;
  budget_ms: number;
  list_reads_after_appear: number;
  landed_in: string;
};

export type FlameMeasurement = {
  activity_window_ms: number;
  /** When, into the observation, the rail clock ticked past the first claim. */
  stale_tick_at_ms: number;
  observed_ms: number;
  reports: number;
  report_ack_ms: number[];
  samples: number;
  dark_samples: number;
  first_dark: { t_ms: number; state: string } | null;
  list_reads: number;
};

const RAIL_LIST_PATH = "/api/timeline/sessions";
/** The anchor's environment. The anchor is hidden and never in the rail; it
 * only needs a page the browser can open. */
const ANCHOR_ENVIRONMENT = "development";

function railRow(page: Page, sessionId: string) {
  return page.locator(
    `[data-testid="session-rail-row"][data-session-id="${sessionId}"]`,
  );
}

/** Count list reads and note when the rail's push stream opens. */
export async function installRailProbes(page: Page): Promise<{ listReads: string[] }> {
  await page.addInitScript(() => {
    const NativeEventSource = window.EventSource;
    const state = window as typeof window & { __railStreamOpen?: boolean };
    state.__railStreamOpen = false;
    window.EventSource = class ObservedEventSource extends NativeEventSource {
      constructor(url: string | URL, init?: EventSourceInit) {
        super(url, init);
        if (String(url).includes("/timeline/sessions/stream")) {
          this.addEventListener("open", () => {
            state.__railStreamOpen = true;
          });
        }
      }
    };
  });
  const listReads: string[] = [];
  page.on("request", (pending) => {
    const url = new URL(pending.url());
    if (url.pathname === RAIL_LIST_PATH) listReads.push(url.search);
  });
  return { listReads };
}

/** Make useWallClock's minute timers fire every `tickMs`. The clock still reads the real time, and no other
 * timer changes: only a delay that ends on the minute, or a one-minute interval, is shortened. */
async function quickenRailClock(page: Page, tickMs: number): Promise<void> {
  await page.addInitScript(
    ({ minute, tick }) => {
      const { setTimeout: nativeTimeout, setInterval: nativeInterval } = window;
      window.setTimeout = ((handler: TimerHandler, delay = 0, ...rest: unknown[]) => {
        const endsOnTheMinute = delay > tick && Math.abs(minute - (Date.now() % minute) - delay) <= 5;
        return nativeTimeout(handler, endsOnTheMinute ? tick : delay, ...rest);
      }) as typeof window.setTimeout;
      window.setInterval = ((handler: TimerHandler, delay = 0, ...rest: unknown[]) =>
        nativeInterval(handler, delay === minute ? tick : delay, ...rest)) as typeof window.setInterval;
    },
    { minute: RAIL_CLOCK_TICK_MS, tick: tickMs },
  );
}

/** Open `anchorSessionId`'s page wide enough for the docked rail and wait
 * until the rail's push stream is connected. */
export async function openRailBeside(page: Page, anchorSessionId: string): Promise<void> {
  await page.setViewportSize({ width: 1600, height: 1000 });
  await page.goto(`/timeline/${anchorSessionId}`, { waitUntil: "domcontentloaded" });
  await expect(page.getByTestId("session-rail")).toBeVisible({ timeout: 20_000 });
  await page.waitForFunction(
    () => (window as typeof window & { __railStreamOpen?: boolean }).__railStreamOpen === true,
    undefined,
    { timeout: 15_000 },
  );
}

/** A session that only anchors the page; it never needs to be in the rail. */
export async function ingestAnchorSession(
  { machine, reader }: GateClients,
  { sessionId, project }: { sessionId: string; project: string },
): Promise<void> {
  const at = new Date(Date.now() - 60_000).toISOString();
  await ingestStorageV2Session(machine, {
    sessionId,
    provider: "claude",
    environment: ANCHOR_ENVIRONMENT,
    project,
    cwd: "/tmp/longhouse-state-propagation",
    providerSessionId: `state-propagation-anchor-${sessionId}`,
    startedAt: at,
    endedAt: at,
    originKind: "test_or_canary",
    hiddenFromDefaultTimeline: true,
    launchActor: "automation",
    launchSurface: "test",
    events: [{ role: "user", content_text: `state propagation anchor ${sessionId}`, timestamp: at }],
  });
  await expect
    .poll(
      async () => {
        const response = await reader.get(`/api/timeline/sessions/${sessionId}/workspace?limit=1`);
        if (!response.ok()) return false;
        const body = await response.json();
        return body.session?.id === sessionId;
      },
      { timeout: 30_000 },
    )
    .toBe(true);
}

/** Register and confirm a Helm launch the way `longhouse claude` does. No
 * transcript yet: the rail must list an empty Helm the server calls open. */
export async function registerLiveHelmSession(
  machine: APIRequestContext,
  { sessionId, project, cwd }: { sessionId: string; project: string; cwd: string },
): Promise<LiveHelmSession> {
  const title = `${project} live row`;
  const launch = await machine.post("/api/sessions/managed-local/this-device", {
    data: {
      cwd,
      provider: "claude",
      project,
      display_name: title,
      launch_actor: "human_shell",
      launch_surface: "terminal",
      session_id: sessionId,
    },
  });
  expect(launch.ok(), `managed-local launch: ${launch.status()} ${await launch.text()}`).toBe(true);
  const body = await launch.json();
  expect(String(body.session_id)).toBe(sessionId);
  const runId = String(body.run_id);
  const confirmed = await machine.post(`/api/agents/sessions/${sessionId}/launch-outcome`, {
    data: { run_id: runId, outcome: "confirmed" },
  });
  expect(confirmed.ok(), `launch-outcome: ${confirmed.status()} ${await confirmed.text()}`).toBe(true);
  const providerSessionId = typeof body.provider_session_id === "string" ? body.provider_session_id : null;
  return {
    sessionId,
    runId,
    provider: "claude",
    deviceId: typeof body.device_id === "string" ? body.device_id : null,
    providerSessionId,
    title,
  };
}

async function postRuntimeEvent(
  machine: APIRequestContext,
  event: Record<string, unknown>,
): Promise<number> {
  const started = Date.now();
  const response = await machine.post("/api/agents/runtime/events/batch", {
    data: { events: [event] },
  });
  const ackMs = Date.now() - started;
  expect(response.ok(), `runtime event: ${response.status()} ${await response.text()}`).toBe(true);
  return ackMs;
}

/** A Claude hook's "thinking" report. */
export function reportThinking(machine: APIRequestContext, live: LiveHelmSession): Promise<number> {
  const occurredAt = new Date().toISOString();
  return postRuntimeEvent(machine, {
    runtime_key: `${live.provider}:${live.sessionId}`,
    session_id: live.sessionId,
    run_id: live.runId,
    provider: live.provider,
    device_id: live.deviceId,
    source: "claude_hook",
    kind: "phase_signal",
    phase: "thinking",
    occurred_at: occurredAt,
    dedupe_key: `state-propagation-phase:${live.sessionId}:${occurredAt}`,
    payload: {},
  });
}

/** The launcher's terminal event when the user closes the Helm terminal
 * (engine/src/managed_terminal.rs ManagedTerminalEvent::to_json). */
export function reportUserClosed(machine: APIRequestContext, live: LiveHelmSession): Promise<number> {
  return postRuntimeEvent(machine, {
    runtime_key: `${live.provider}:${live.sessionId}`,
    session_id: live.sessionId,
    run_id: live.runId,
    provider: live.provider,
    device_id: live.deviceId,
    source: "claude_channel_wrapper",
    kind: "terminal_signal",
    phase: "finished",
    occurred_at: new Date().toISOString(),
    dedupe_key: `state-propagation-terminal:${live.sessionId}:${live.runId}`,
    payload: {
      managed_transport: "claude_channel_bridge",
      provider_session_id: live.providerSessionId,
      terminal_state: "session_ended",
      terminal_reason: "user_closed",
      terminal_source: "claude_channel_wrapper",
      exit_code: 0,
    },
  });
}

/** Wait (every animation frame) until the row is listed under Live now, or
 * is no longer; returns the page's wall clock at that frame. */
async function frameWhenLive(
  page: Page,
  sessionId: string,
  live: boolean,
  timeoutMs: number,
): Promise<number> {
  const handle = await page.waitForFunction(
    ({ id, wantLive }) => {
      const row = document.querySelector(
        `[data-testid="session-rail-row"][data-session-id="${id}"]`,
      );
      const isLive = row?.getAttribute("data-group") === "open";
      return isLive === wantLive ? Date.now() : false;
    },
    { id: sessionId, wantLive: live },
    { polling: "raf", timeout: timeoutMs },
  );
  return (await handle.jsonValue()) as number;
}

/** What the server and the rail say about the row, for a failure message. */
async function describeRow(page: Page, reader: APIRequestContext, sessionId: string): Promise<string> {
  const response = await reader.get(`/api/timeline/sessions/${sessionId}`);
  let served = `served ${response.status()}`;
  if (response.ok()) {
    const state = (await response.json()).session_state ?? {};
    served = JSON.stringify({
      mode: state.mode,
      working_set: state.working_set,
      activity: state.activity,
      run: state.run,
      launch: state.launch,
      disposition: state.disposition,
      primary: state.presentation?.primary?.key,
    });
  }
  const list = await reader.get(`${RAIL_LIST_PATH}?limit=50`);
  const listed = list.ok()
    ? ((await list.json()).sessions ?? []).some(
        (card: { head?: { id?: string } }) => card.head?.id === sessionId,
      )
    : `list ${list.status()}`;
  const rail = await page
    .locator('[data-testid="session-rail-row"]')
    .evaluateAll((rows) =>
      rows.map((row) => `${row.getAttribute("data-session-id")}:${row.getAttribute("data-group")}`),
    );
  return `server=${served} listed=${listed} rail=${JSON.stringify(rail)}`;
}

async function appearUnderLiveNow(page: Page, reader: APIRequestContext, live: LiveHelmSession): Promise<number> {
  try {
    return await frameWhenLive(page, live.sessionId, true, APPEAR_IN_LIVE_NOW_BUDGET_MS);
  } catch (error) {
    throw new Error(
      `rail row ${live.sessionId} never appeared under Live now: ${await describeRow(page, reader, live.sessionId)}`,
      { cause: error },
    );
  }
}

/**
 * The live row appears under Live now, then the launcher's user-closed
 * terminal event takes it out within LEAVE_LIVE_NOW_BUDGET_MS with no list
 * read in between.
 */
export async function proveLeavesLiveNow(
  page: Page,
  { machine, reader }: GateClients,
  live: LiveHelmSession,
  listReads: string[],
): Promise<LeaveLiveNowMeasurement> {
  const appearStarted = Date.now();
  await reportThinking(machine, live);
  const appearedAt = await appearUnderLiveNow(page, reader, live);
  const appearMs = appearedAt - appearStarted;
  const readsAtAppear = listReads.length;

  const terminalStarted = Date.now();
  const terminalAckMs = await reportUserClosed(machine, live);
  let leftAt: number;
  try {
    leftAt = await frameWhenLive(page, live.sessionId, false, LEAVE_LIVE_NOW_BUDGET_MS + 3_000);
  } catch (error) {
    throw new Error(
      `rail row ${live.sessionId} still under Live now ${LEAVE_LIVE_NOW_BUDGET_MS + 3_000} ms after the user-closed terminal event: ${await describeRow(page, reader, live.sessionId)}`,
      { cause: error },
    );
  }
  const leaveMs = leftAt - terminalStarted;
  const landedIn =
    (await railRow(page, live.sessionId).getAttribute("data-group", { timeout: 1_000 }).catch(() => null)) ??
    "removed";
  const measurement: LeaveLiveNowMeasurement = {
    appear_ms: appearMs,
    terminal_ack_ms: terminalAckMs,
    leave_ms: leaveMs,
    budget_ms: LEAVE_LIVE_NOW_BUDGET_MS,
    list_reads_after_appear: listReads.length - readsAtAppear,
    landed_in: landedIn,
  };
  expect(leaveMs, `left Live now after ${leaveMs} ms`).toBeLessThanOrEqual(LEAVE_LIVE_NOW_BUDGET_MS);
  // Pushed, not re-read.
  expect(measurement.list_reads_after_appear, "rail list reads between appear and leave").toBe(0);
  return measurement;
}

/**
 * Keep the session working with a fresh hook report every
 * ACTIVITY_REPORT_INTERVAL_MS, past the rail clock tick that would put out a
 * flame still holding the first report (see ACTIVITY_OBSERVATION_MS), so the
 * flame on the unselected row stays lit only when later reports reach it.
 * Sampled every animation frame and on every rail mutation.
 */
export async function proveFlameStaysLit(
  page: Page,
  { machine, reader }: GateClients,
  live: LiveHelmSession,
  listReads: string[],
  railClockTickMs: number,
): Promise<FlameMeasurement> {
  const reportAcks: number[] = [await reportThinking(machine, live)];
  await appearUnderLiveNow(page, reader, live);
  await expect(railRow(page, live.sessionId).locator(".session-rail__status")).toHaveAttribute(
    "data-state",
    "working",
    { timeout: 5_000 },
  );
  // A claim with no window never goes stale, and the case would prove nothing.
  const served = await reader.get(`/api/timeline/sessions/${live.sessionId}`);
  expect(served.ok(), `served state: ${served.status()}`).toBe(true);
  const activity = (await served.json()).session_state?.activity ?? {};
  const firstValidUntil = Date.parse(activity.valid_until);
  const windowMs = firstValidUntil - Date.parse(activity.observed_at);
  expect(windowMs, `served activity window ${JSON.stringify(activity)}`).toBeLessThan(
    RAIL_CLOCK_TICK_MS,
  );
  // By then a rail clock tick has found the first claim stale. The real clock
  // ticks on the minute; a quickened one, at most one tick after expiry.
  const staleTick =
    railClockTickMs === RAIL_CLOCK_TICK_MS
      ? Math.ceil((firstValidUntil + 1) / RAIL_CLOCK_TICK_MS) * RAIL_CLOCK_TICK_MS
      : firstValidUntil + railClockTickMs;
  const readsAtStart = listReads.length;

  await page.evaluate((id) => {
    type Sampler = { samples: number; dark: { t: number; state: string }[]; stop: () => void };
    const started = Date.now();
    const sampler: Sampler = { samples: 0, dark: [], stop: () => {} };
    const sample = () => {
      sampler.samples += 1;
      const row = document.querySelector(
        `[data-testid="session-rail-row"][data-session-id="${id}"]`,
      );
      const group = row?.getAttribute("data-group") ?? "removed";
      const lamp = row?.querySelector(".session-rail__status")?.getAttribute("data-state") ?? "none";
      if (group !== "open" || lamp !== "working") {
        sampler.dark.push({ t: Date.now() - started, state: `${group}/${lamp}` });
      }
    };
    const observer = new MutationObserver(sample);
    observer.observe(document.querySelector('[data-testid="session-rail"]') ?? document.body, {
      subtree: true,
      childList: true,
      attributes: true,
      attributeFilter: ["data-state", "data-group"],
    });
    let frame = 0;
    const tick = () => {
      sample();
      frame = requestAnimationFrame(tick);
    };
    frame = requestAnimationFrame(tick);
    sampler.stop = () => {
      observer.disconnect();
      cancelAnimationFrame(frame);
    };
    (window as unknown as { __flameSampler: Sampler }).__flameSampler = sampler;
  }, live.sessionId);

  const observeStarted = Date.now();
  const observeUntil = Math.max(observeStarted + ACTIVITY_OBSERVATION_MS, staleTick + RAIL_CLOCK_TICK_MARGIN_MS);
  while (Date.now() < observeUntil) {
    // The producer's cadence, not a wait for state: the sampler watches the row meanwhile.
    await new Promise((resolve) => setTimeout(resolve, Math.min(ACTIVITY_REPORT_INTERVAL_MS, observeUntil - Date.now())));
    if (Date.now() < observeUntil) reportAcks.push(await reportThinking(machine, live));
  }
  const observedMs = Date.now() - observeStarted;
  const result = await page.evaluate(() => {
    const sampler = (window as unknown as {
      __flameSampler: { samples: number; dark: { t: number; state: string }[]; stop: () => void };
    }).__flameSampler;
    sampler.stop();
    return { samples: sampler.samples, dark: sampler.dark };
  });
  const measurement: FlameMeasurement = {
    activity_window_ms: windowMs,
    stale_tick_at_ms: staleTick - observeStarted,
    observed_ms: observedMs,
    reports: reportAcks.length,
    report_ack_ms: reportAcks,
    samples: result.samples,
    dark_samples: result.dark.length,
    first_dark: result.dark[0] ? { t_ms: result.dark[0].t, state: result.dark[0].state } : null,
    list_reads: listReads.length - readsAtStart,
  };
  expect(measurement.samples, "flame samples").toBeGreaterThan(100);
  expect(
    measurement.dark_samples,
    `flame went out: first at ${measurement.first_dark?.t_ms} ms as ${measurement.first_dark?.state}`,
  ).toBe(0);
  return measurement;
}

/** Hide a session this gate created (a 404 means it never materialized);
 * never touches any other session. */
export async function retireSession(machine: APIRequestContext, sessionId: string): Promise<void> {
  const hidden = await machine.patch(`/api/agents/sessions/${sessionId}/preferences`, {
    data: { hidden: true },
  });
  if (hidden.status() === 404) return;
  if (!hidden.ok() || (await hidden.json()).hidden !== true) {
    throw new Error(`hide ${sessionId}: ${hidden.status()} ${await hidden.text()}`);
  }
}

export type StatePropagationCase = "leave_live_now" | "flame_stays_lit";

/**
 * One gate case end to end: an anchor session whose page holds the rail, a
 * live Helm session as the unselected row under test, the assertions, and
 * retirement of both sessions whatever the outcome. Prints one
 * `[state-propagation] <case> {json}` line and returns the measurement.
 */
export async function runStatePropagationCase(
  kind: StatePropagationCase,
  { page, clients, railClockTickMs = RAIL_CLOCK_TICK_MS }: { page: Page; clients: GateClients; railClockTickMs?: number },
): Promise<LeaveLiveNowMeasurement | FlameMeasurement> {
  const { machine } = clients;
  const project = `state-propagation-${randomUUID().slice(0, 8)}`;
  const cwd = `/tmp/longhouse-state-propagation/${project}`;
  const anchorId = randomUUID();
  const liveId = randomUUID();
  try {
    await ingestAnchorSession(clients, { sessionId: anchorId, project });
    const live = await registerLiveHelmSession(machine, { sessionId: liveId, project, cwd });
    const { listReads } = await installRailProbes(page);
    if (railClockTickMs !== RAIL_CLOCK_TICK_MS) await quickenRailClock(page, railClockTickMs);
    await openRailBeside(page, anchorId);
    const measurement =
      kind === "leave_live_now"
        ? await proveLeavesLiveNow(page, clients, live, listReads)
        : await proveFlameStaysLit(page, clients, live, listReads, railClockTickMs);
    console.log(formatMeasurement(kind, measurement));
    return measurement;
  } finally {
    const failures: unknown[] = [];
    for (const sessionId of [liveId, anchorId]) {
      await retireSession(machine, sessionId).catch((error) => failures.push(error));
    }
    if (failures.length > 0) throw new AggregateError(failures, "state-propagation cleanup failed");
  }
}

/** One line per measurement, greppable from a job log. */
export function formatMeasurement(kind: string, measurement: object): string {
  return `[state-propagation] ${kind} ${JSON.stringify(measurement)}`;
}
