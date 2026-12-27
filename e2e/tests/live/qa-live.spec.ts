/**
 * Live QA harness for the Longhouse production instance.
 *
 * Designed to run after every deploy — headless, ~60s, exit 0=pass exit 1=fail.
 * Uses the hosted runtime-token/device-token flow shared by the other live suites.
 *
 * Run via: ./scripts/qa-live.sh
 * Or:      make qa-live
 */

import {
  test,
  expect,
  isIgnorablePlaywrightArtifactError,
  readBrowserSessionToken,
  buildRuntimeTokenStorageState,
} from "./fixtures";
import type { Page } from "@playwright/test";
import { waitForPageReady } from "../helpers/ready-signals";

// ---------------------------------------------------------------------------
// Shared error collectors
// ---------------------------------------------------------------------------

// Known benign console noise to suppress (browser extensions, HMR, etc.)
const BENIGN_CONSOLE_PATTERNS = [
  /Download the React DevTools/,
  /\[HMR\]/,
  /Failed to load resource.*favicon/i,
  // Response collection below records owned frontend/API failures with the
  // exact URL and status. Chromium's generic console message omits the URL,
  // so treating it as authoritative makes a third-party font CDN outage look
  // like a Longhouse 500.
  /^Failed to load resource: the server responded with a status of \d+/i,
  /Content Security Policy/,
];

/** Attach console error + 4xx/5xx response collectors to a page. */
function attachErrorCollectors(
  page: Page,
  frontendBaseUrl: string,
  apiBaseUrl: string,
): {
  consoleErrors: string[];
  serverErrors: string[];
} {
  const consoleErrors: string[] = [];
  const serverErrors: string[] = [];
  const ownedOrigins = new Set(
    [frontendBaseUrl, apiBaseUrl]
      .filter(Boolean)
      .map((url) => new URL(url).origin),
  );

  page.on("console", (msg) => {
    if (msg.type() === "error") {
      const text = msg.text();
      if (!BENIGN_CONSOLE_PATTERNS.some((p) => p.test(text))) {
        consoleErrors.push(text);
      }
    }
  });

  page.on("response", (response) => {
    const url = response.url();
    const status = response.status();
    const owned = ownedOrigins.has(new URL(url).origin);
    // Catch all owned 5xx responses, including static assets, and ALL owned API
    // 4xx responses (including 401: an authenticated browser page must never
    // receive an unexpected 401 on any owned /api/ endpoint).
    if (
      owned &&
      (status >= 500 || (url.includes("/api/") && status >= 400))
    ) {
      serverErrors.push(`${status} ${url}`);
    }
  });

  return { consoleErrors, serverErrors };
}

/** Save a failure screenshot and throw a descriptive error. */
async function failWithScreenshot(
  page: Page,
  testName: string,
  message: string,
): Promise<never> {
  const path = `/tmp/qa-live-fail-${testName.replace(/\s+/g, "-")}.png`;
  await page.screenshot({ path, fullPage: false }).catch(() => {});
  throw new Error(`${message}\nScreenshot saved: ${path}`);
}

/**
 * Scope the timeline's list, its live stream and recall to the owned fixture's
 * project. The stream's snapshot paints the list too: with only the list read
 * scoped, an unscoped snapshot (empty on a fresh QA tenant, whose sessions are
 * all test sessions) that landed after it left the first-run screen up, with
 * no toolbar or search box.
 */
async function scopeTimelineToOwnedProject(
  page: Page,
  project: string,
): Promise<void> {
  const scoped = (raw: string): string => {
    const url = new URL(raw);
    url.searchParams.set("project", project);
    url.searchParams.set("include_test", "true");
    url.searchParams.set("include_automation", "true");
    return url.toString();
  };
  for (const path of ["/api/timeline/sessions", "/api/timeline/recall"]) {
    await page.route(`**${path}**`, async (route) => {
      const url = route.request().url();
      if (new URL(url).pathname !== path) {
        await route.continue();
        return;
      }
      const response = await route.fetch({ url: scoped(url) });
      await route.fulfill({ response });
    });
  }
  // Registered last, so it answers first. A stream never ends, so it goes on
  // to the scoped URL instead of being fetched and replayed.
  await page.route("**/api/timeline/sessions/stream**", (route) =>
    route.continue({ url: scoped(route.request().url()) }),
  );
}

async function waitForLivePageReady(
  page: Page,
  testName: string,
  message: string,
  timeout: number = 15_000,
): Promise<void> {
  await waitForPageReady(page, { timeout }).catch(async () => {
    await failWithScreenshot(page, testName, message);
  });
}

// ---------------------------------------------------------------------------
// Test 1: Auth + Timeline loads
// ---------------------------------------------------------------------------

test("auth + timeline loads with session rows or an empty state", async ({
  context,
  frontendBaseUrl,
  apiBaseUrl,
}) => {
  test.setTimeout(20_000);

  const page = await context.newPage();
  const { consoleErrors, serverErrors } = attachErrorCollectors(
    page,
    frontendBaseUrl,
    apiBaseUrl,
  );

  let authFailed = false;
  page.on("response", (response) => {
    if (
      response.url().includes("/api/timeline/sessions") &&
      response.status() === 401
    ) {
      authFailed = true;
    }
  });

  await page.goto("/timeline", { waitUntil: "domcontentloaded" });

  let timelineReady = false;
  for (let attempt = 1; attempt <= 2; attempt++) {
    const ready = await waitForPageReady(page, { timeout: 12_000 })
      .then(() => true)
      .catch(() => false);

    if (ready) {
      timelineReady = true;
      break;
    }

    if (
      authFailed ||
      serverErrors.length > 0 ||
      consoleErrors.length > 0 ||
      attempt === 2
    ) {
      break;
    }

    await page.reload({ waitUntil: "domcontentloaded" });
  }

  if (!timelineReady) {
    await failWithScreenshot(
      page,
      "timeline-not-ready",
      "Timeline never reached data-ready=true. The app stayed in its loading shell.",
    );
  }

  if (authFailed) {
    await failWithScreenshot(
      page,
      "timeline-auth",
      "Auth failure: /api/timeline/sessions returned 401. Check SMOKE_RUNTIME_TOKEN.",
    );
  }

  if (serverErrors.length > 0) {
    await failWithScreenshot(
      page,
      "timeline-500",
      `Server errors on timeline: ${serverErrors.join(", ")}`,
    );
  }

  if (consoleErrors.length > 0) {
    await failWithScreenshot(
      page,
      "timeline-console",
      `JS errors on timeline: ${consoleErrors.join(" | ")}`,
    );
  }

  const rowCount = await page.getByTestId("session-row").count();
  // A freshly reprovisioned canary is allowed to have no transcript rows. The
  // rendered empty state proves auth, data readiness, and the timeline shell
  // without coupling deploy QA to retained tenant data.
  const emptyStateVisible = await page
    .locator(".sessions-hero-empty")
    .isVisible()
    .catch(() => false);
  expect(
    rowCount > 0 || emptyStateVisible,
    `Expected session rows or the guided empty state on /timeline, found ${rowCount} rows.`,
  ).toBe(true);

  await page.close();
});

// ---------------------------------------------------------------------------
// Test 2: Removed routes resolve to timeline
// ---------------------------------------------------------------------------

test("removed route auth fallback resolves to timeline", async ({
  browser,
  frontendBaseUrl,
}) => {
  test.setTimeout(30_000);

  const browserToken = readBrowserSessionToken();
  if (!browserToken) {
    test.skip(true, "SMOKE_BROWSER_SESSION_TOKEN / SMOKE_RUNTIME_TOKEN not set");
    return;
  }
  const baseOrigin = new URL(frontendBaseUrl).origin;
  const context = await browser.newContext({ baseURL: baseOrigin });
  const page = await context.newPage();

  const gotoAllowingExpectedAuthRedirect = async (url: string) => {
    const navigation = page.goto(url, { waitUntil: "domcontentloaded" }).catch((error) => {
      // LoginPage immediately hands hosted users to the control plane. Chromium
      // reports that expected document replacement as ERR_ABORTED even though
      // the navigation continues and the next URL is the supported auth page.
      if (!(error instanceof Error) || !error.message.includes("net::ERR_ABORTED")) {
        throw error;
      }
    });
    await navigation;
  };

  try {
    // /loop is a removed SPA route. The supported unauthenticated contract is
    // the configured tenant login handoff, not a hard-coded control hostname.
    const methodsResponse = await context.request.get(
      `${baseOrigin}/api/auth/methods`,
    );
    expect(
      methodsResponse.ok(),
      `GET /api/auth/methods returned ${methodsResponse.status()}`,
    ).toBe(true);
    const methods = await methodsResponse.json();
    const configuredLoginUrl =
      typeof methods?.sso_login_url === "string"
        ? new URL(methods.sso_login_url)
        : null;

    if (methods?.sso === true) {
      expect(
        configuredLoginUrl,
        "SSO-enabled tenants must publish their configured login URL",
      ).not.toBeNull();
    }

    await gotoAllowingExpectedAuthRedirect(`${baseOrigin}/loop`);

    if (methods?.sso === true) {
      await expect(page).toHaveURL(
        (url) =>
          url.origin === configuredLoginUrl?.origin &&
          url.pathname === configuredLoginUrl?.pathname,
        { timeout: 15_000 },
      );
    } else {
      await expect(page).toHaveURL(
        (url) => url.origin === baseOrigin && url.pathname === "/login",
        { timeout: 15_000 },
      );
    }

    // --- Part 2: authenticated removed /loop route lands on the supported home route ---
    const state = buildRuntimeTokenStorageState(baseOrigin, browserToken);
    await context.addCookies(state.cookies);
    await gotoAllowingExpectedAuthRedirect(`${baseOrigin}/loop`);
    await expect(page).toHaveURL(
      (url) => url.origin === baseOrigin && url.pathname === "/timeline",
      { timeout: 20_000 },
    );
  } catch (error) {
    await failWithScreenshot(
      page,
      "loop-auth-round-trip",
      error instanceof Error ? error.message : String(error),
    );
  } finally {
    await context.close().catch((error) => {
      if (!isIgnorablePlaywrightArtifactError(error)) {
        throw error;
      }
    });
  }
});

test("forum route redirects to timeline without auth errors", async ({
  context,
  frontendBaseUrl,
  apiBaseUrl,
}) => {
  // Budget includes auth checks + redirect + timeline render.
  test.setTimeout(45_000);

  const page = await context.newPage();
  const { consoleErrors, serverErrors } = attachErrorCollectors(
    page,
    frontendBaseUrl,
    apiBaseUrl,
  );

  const authErrors: string[] = [];
  page.on("response", (response) => {
    if (response.url().includes("/api/") && response.status() === 401) {
      authErrors.push(response.url());
    }
  });

  await page.goto("/forum", { waitUntil: "domcontentloaded" });
  await expect(page).toHaveURL(/\/timeline(\/.*)?(\?.*)?$/, {
    timeout: 10_000,
  });

  await waitForLivePageReady(
    page,
    "forum-redirect-not-ready",
    "Redirect from /forum reached /timeline but never became interactive.",
  );

  if (authErrors.length > 0) {
    await failWithScreenshot(
      page,
      "forum-redirect-auth",
      `Auth failures while loading /forum redirect: ${authErrors.join(", ")}`,
    );
  }

  if (serverErrors.length > 0) {
    await failWithScreenshot(
      page,
      "forum-redirect-500",
      `Server errors while loading /forum redirect: ${serverErrors.join(", ")}`,
    );
  }

  if (consoleErrors.length > 0) {
    await failWithScreenshot(
      page,
      "forum-redirect-console",
      `JS errors while loading /forum redirect: ${consoleErrors.join(" | ")}`,
    );
  }

  await page
    .locator(
      '.sessions-page, .sessions-hero-empty, [data-testid="session-row"]',
    )
    .first()
    .waitFor({ timeout: 10_000 })
    .catch(async () => {
      await failWithScreenshot(
        page,
        "forum-redirect-empty",
        "Redirect from /forum became ready but did not render timeline content.",
      );
    });

  await page.close();
});

// ---------------------------------------------------------------------------
// Test 3: Session detail loads events
// ---------------------------------------------------------------------------

test("owned canary transcript detail renders exact events", async ({
  context,
  agentsRequest,
  frontendBaseUrl,
  apiBaseUrl,
  hostedQaTranscript,
}) => {
  test.setTimeout(45_000);

  const candidateSessionIds = [hostedQaTranscript.sessionId];
  const eventsResponse = await agentsRequest.get(
    `/api/agents/sessions/${hostedQaTranscript.sessionId}/events?limit=20`,
  );
  expect(
    eventsResponse.ok(),
    `Owned fixture events returned ${eventsResponse.status()}: ${await eventsResponse.text()}`,
  ).toBe(true);
  const eventsBody = await eventsResponse.json();
  const eventTexts = (
    Array.isArray(eventsBody?.events) ? eventsBody.events : []
  )
    .map((event: { content_text?: unknown }) => event.content_text)
    .filter((text: unknown): text is string => typeof text === "string");
  expect(eventTexts).toEqual(
    expect.arrayContaining([
      hostedQaTranscript.userText,
      hostedQaTranscript.assistantText,
    ]),
  );

  const page = await context.newPage();

  const { consoleErrors, serverErrors } = attachErrorCollectors(
    page,
    frontendBaseUrl,
    apiBaseUrl,
  );
  const authErrors: string[] = [];
  let detailPath = "";
  const timelineItems = page.locator(
    '[data-testid="session-timeline-row"], button[id^="event-"], .timeline-row, .event-item',
  );

  page.on("response", (response) => {
    const url = response.url();
    if (
      url.includes(detailPath) &&
      (response.status() === 401 || response.status() === 403)
    ) {
      authErrors.push(`${response.status()} ${url}`);
    }
  });

  const emptySessionIds: string[] = [];
  let renderedSessionId: string | null = null;

  for (const sessionId of candidateSessionIds) {
    authErrors.length = 0;
    detailPath = `/api/timeline/sessions/${sessionId}`;

    await page.goto(`/timeline/${sessionId}`, {
      waitUntil: "domcontentloaded",
    });

    await waitForLivePageReady(
      page,
      "session-detail-not-ready",
      `Session detail for ${sessionId} never reached data-ready=true.`,
    );

    if (authErrors.length > 0) {
      await failWithScreenshot(
        page,
        "session-detail-auth",
        `Auth failures on session detail: ${authErrors.join(", ")}`,
      );
    }

    const renderedTimeline = await timelineItems
      .first()
      .waitFor({ timeout: 4_000 })
      .then(() => true)
      .catch(() => false);
    if (renderedTimeline) {
      renderedSessionId = sessionId;
      break;
    }
    emptySessionIds.push(sessionId);
  }

  if (!renderedSessionId) {
    await failWithScreenshot(
      page,
      "session-detail",
      `No compatible timeline items found in ${candidateSessionIds.length} candidate sessions. Empty detail candidates: ${emptySessionIds.join(", ")}. Expected [data-testid=\"session-timeline-row\"], button[id^=\"event-\"], .timeline-row, or .event-item.`,
    );
  }

  if (serverErrors.length > 0) {
    await failWithScreenshot(
      page,
      "session-detail-500",
      `Server errors on session detail: ${serverErrors.join(", ")}`,
    );
  }

  if (consoleErrors.length > 0) {
    await failWithScreenshot(
      page,
      "session-detail-console",
      `JS errors on session detail: ${consoleErrors.join(" | ")}`,
    );
  }

  const eventCount = await timelineItems.count();
  expect(
    eventCount,
    `Expected at least 1 compatible timeline item in session ${renderedSessionId}`,
  ).toBeGreaterThan(0);
  await expect(
    page
      .getByTestId("session-timeline-list")
      .getByText(hostedQaTranscript.userText, { exact: true }),
  ).toBeVisible();
  await expect(
    page
      .getByTestId("session-timeline-list")
      .getByText(hostedQaTranscript.assistantText, { exact: true }),
  ).toBeVisible();

  await page.close();
});

// ---------------------------------------------------------------------------
// Test 4: Health + API sanity
// ---------------------------------------------------------------------------

test("health endpoint confirms the hot lane is ready", async ({
  agentsRequest,
}) => {
  test.setTimeout(10_000);

  const res = await agentsRequest.get("/api/health");
  expect(res.ok(), `GET /api/health returned ${res.status()}`).toBe(true);

  const body = await res.json();
  if (body.status === "degraded") {
    const ready = await agentsRequest.get("/api/readyz");
    expect(ready.ok(), `GET /api/readyz returned ${ready.status()}`).toBe(true);
    const readiness = await ready.json();
    expect(readiness.status).toBe("ready_with_archive_degraded");
  } else {
    expect(
      body.status,
      `Expected health.status to be "healthy" or "ok", got: ${body.status}`,
    ).toMatch(/^(healthy|ok)$/);
  }
});

test("agents sessions API returns list", async ({ agentsRequest }) => {
  test.setTimeout(10_000);

  const res = await agentsRequest.get("/api/agents/sessions?limit=5");
  expect(
    res.ok(),
    `GET /api/agents/sessions returned ${res.status()} — auth may be broken`,
  ).toBe(true);

  const body = await res.json();
  const sessions = body?.sessions ?? body ?? [];
  expect(
    Array.isArray(sessions),
    `Expected sessions to be an array, got: ${JSON.stringify(body).slice(0, 200)}`,
  ).toBe(true);
});

test("owned imported transcript never exposes live composer", async ({
  context,
  hostedQaCohort,
}) => {
  test.setTimeout(20_000);

  const sessionId = hostedQaCohort.sessions.recent_closed.sessionId;

  const workspaceResponse = await context.request.get(
    `/api/timeline/sessions/${sessionId}/workspace?limit=5`,
  );
  expect(
    workspaceResponse.ok(),
    `GET /api/timeline/sessions/${sessionId}/workspace returned ${workspaceResponse.status()}`,
  ).toBe(true);

  const workspace = await workspaceResponse.json();
  const session = workspace?.session;
  expect(session?.capabilities?.live_control_available).toBe(false);
  expect(session?.capabilities?.reply_to_live_session_available).toBe(false);
  expect(session?.capabilities?.can_follow_up).toBe(false);
  expect(session?.capabilities?.can_steer_active_turn).toBe(false);
  expect(session?.capabilities?.host_reattach_available).toBe(false);
  expect(session?.capabilities?.composer_enabled).toBe(false);
  expect(session?.capabilities?.attach_images ?? false).toBe(false);
});

// ---------------------------------------------------------------------------
// Launch picker: workspace suggestions via the browser-cookie surface
//
// The iOS launch sheet and web new-session composer both read workspace
// suggestions through the cookie-authed /api/timeline/machines/{id}/workspaces
// endpoint. The /api/agents/* sibling is device-token-only and 401s for those
// clients. This test exercises the SAME auth path the apps use, so an endpoint
// or auth-surface regression fails the deploy instead of landing on a human.
// ---------------------------------------------------------------------------

test("launch picker: workspaces, models, and browser-cookie surfaces load cleanly", async ({
  context,
}) => {
  test.setTimeout(20_000);

  // Exercise the browser-cookie surface on Rust-intercepted routes even on a
  // fresh canary tenant with zero enrolled machines.
  const [filtersResponse, summaryResponse, machinesResponse] = await Promise.all([
    context.request.get("/api/timeline/filters"),
    context.request.get("/api/timeline/sessions/summary"),
    context.request.get("/api/timeline/machines"),
  ]);
  expect(
    filtersResponse.ok(),
    `GET /api/timeline/filters returned ${filtersResponse.status()}: browser cookie auth may be broken`,
  ).toBe(true);
  expect(
    summaryResponse.ok(),
    `GET /api/timeline/sessions/summary returned ${summaryResponse.status()}: browser cookie auth may be broken`,
  ).toBe(true);
  expect(
    machinesResponse.ok(),
    `GET /api/timeline/machines returned ${machinesResponse.status()}: browser cookie auth may be broken`,
  ).toBe(true);
  const machines = (await machinesResponse.json())?.machines ?? [];
  expect(Array.isArray(machines), "machines should be an array").toBe(true);

  const deviceId: string =
    machines.length > 0 ? String(machines[0].device_id) : "qa-probe";
  const [workspacesResponse, modelsResponse] = await Promise.all([
    context.request.get(
      `/api/timeline/machines/${encodeURIComponent(deviceId)}/workspaces?limit=12`,
    ),
    context.request.get(
      `/api/timeline/machines/${encodeURIComponent(deviceId)}/models`,
    ),
  ]);
  expect(
    workspacesResponse.ok(),
    `GET /api/timeline/machines/${deviceId}/workspaces returned ${workspacesResponse.status()}: ` +
      `launch picker is broken for the browser/iOS auth surface`,
  ).toBe(true);
  expect(
    modelsResponse.ok(),
    `GET /api/timeline/machines/${deviceId}/models returned ${modelsResponse.status()}: ` +
      `model picker is broken for the browser/iOS auth surface`,
  ).toBe(true);

  const body = await workspacesResponse.json();
  expect(body.device_id, "response echoes the requested device_id").toBe(
    deviceId,
  );
  expect(Array.isArray(body.workspaces), "workspaces should be an array").toBe(
    true,
  );

  const modelsBody = await modelsResponse.json();
  expect(modelsBody.device_id, "models response echoes the requested device_id").toBe(
    deviceId,
  );
  expect(Array.isArray(modelsBody.providers), "providers should be an array").toBe(
    true,
  );

  // The machine's own home comes first, as a new terminal opens there. The rest
  // are ranked by use, each a path the machine can start in as written:
  // absolute, or relative to its home.
  expect(body.workspaces[0]?.path, "a new session starts in home").toBe("~");
  let previousScore = Infinity;
  for (const workspace of body.workspaces.slice(1)) {
    expect(typeof workspace.path).toBe("string");
    expect(
      /^(\/|~\/)/.test(workspace.path),
      `workspace path should be absolute or under home: ${workspace.path}`,
    ).toBe(true);
    expect(typeof workspace.label).toBe("string");
    expect(typeof workspace.score).toBe("number");
    expect(typeof workspace.session_count).toBe("number");
    expect(
      workspace.score <= previousScore,
      "workspaces must be ranked by descending score",
    ).toBe(true);
    previousScore = workspace.score;
  }
});

test("new session page (/timeline/new) loads cleanly without auth or API errors", async ({
  context,
  frontendBaseUrl,
  apiBaseUrl,
}) => {
  test.setTimeout(25_000);

  const page = await context.newPage();
  const { consoleErrors, serverErrors } = attachErrorCollectors(
    page,
    frontendBaseUrl,
    apiBaseUrl,
  );

  const machinesPromise = page.waitForResponse(
    (response) => new URL(response.url()).pathname === "/api/timeline/machines",
    { timeout: 15_000 },
  );

  await page.goto("/timeline/new", { waitUntil: "domcontentloaded" });
  await waitForLivePageReady(
    page,
    "new-session-not-ready",
    "New session page (/timeline/new) never reached data-ready=true.",
  );

  const machinesResponse = await machinesPromise;
  expect(
    machinesResponse.ok(),
    `GET /api/timeline/machines returned ${machinesResponse.status()} on /timeline/new`,
  ).toBe(true);

  // If a machine was auto-selected, its recent-workspaces read follows; wait briefly for it
  // (none comes when no machine is selected) so the error note below has had its chance to render.
  await page
    .waitForResponse(
      (response) => /^\/api\/timeline\/machines\/[^/]+\/workspaces$/.test(new URL(response.url()).pathname),
      { timeout: 5_000 },
    )
    .catch(() => {});

  const workspaceError = await page
    .getByText("Couldn't load recent workspaces")
    .isVisible()
    .catch(() => false);
  if (workspaceError) {
    await failWithScreenshot(
      page,
      "new-session-workspaces-error",
      "New session page rendered the workspace fetch error note.",
    );
  }

  if (serverErrors.length > 0) {
    await failWithScreenshot(
      page,
      "new-session-api-errors",
      `API/asset errors on /timeline/new: ${serverErrors.join(", ")}`,
    );
  }

  if (consoleErrors.length > 0) {
    await failWithScreenshot(
      page,
      "new-session-console",
      `JS errors on /timeline/new: ${consoleErrors.join(" | ")}`,
    );
  }

  await page.close();
});

// ---------------------------------------------------------------------------
// Test 6: Timeline search finds the owned fixture
// ---------------------------------------------------------------------------

test("timeline search finds the owned fixture", async ({
  context,
  agentsRequest,
  hostedQaTranscript,
  frontendBaseUrl,
  apiBaseUrl,
}) => {
  test.setTimeout(20_000);

  const page = await context.newPage();
  const { consoleErrors, serverErrors } = attachErrorCollectors(
    page,
    frontendBaseUrl,
    apiBaseUrl,
  );
  const authErrors: string[] = [];
  page.on("response", (response) => {
    if (response.url().includes("/api/") && response.status() === 401) {
      authErrors.push(response.url());
    }
  });
  await scopeTimelineToOwnedProject(page, hostedQaTranscript.project);

  await expect
    .poll(
      async () => {
        const params = new URLSearchParams({
          include_test: "true",
          include_automation: "true",
          query: hostedQaTranscript.searchText,
          limit: "10",
        });
        const response = await agentsRequest.get(
          `/api/agents/sessions?${params}`,
        );
        if (!response.ok()) return false;
        const body = await response.json();
        const sessions = Array.isArray(body?.sessions) ? body.sessions : [];
        return sessions.some(
          (session: { id?: unknown }) =>
            session.id === hostedQaTranscript.sessionId,
        );
      },
      { timeout: 20_000, intervals: [500, 1_000, 2_000] },
    )
    .toBe(true);

  await page.goto("/timeline", { waitUntil: "domcontentloaded" });
  await waitForLivePageReady(
    page,
    "timeline-search-not-ready",
    "Timeline never became interactive before searching.",
  );

  // One search box runs keyword and meaning lanes together; there is no AI toggle.
  const search = page.getByPlaceholder("Search sessions");
  await search.waitFor({ timeout: 10_000 });
  await search.fill(hostedQaTranscript.searchText);
  // The unscoped stream snapshot paints first; wait for the debounced search to replace it.
  await expect
    .poll(
      () =>
        page
          .getByTestId("session-row")
          .evaluateAll((rows) =>
            rows
              .map((row) => row.getAttribute("data-session-id"))
              .filter((id): id is string => Boolean(id)),
          ),
      { timeout: 15_000, intervals: [250, 500, 1_000] },
    )
    .toEqual([hostedQaTranscript.sessionId]);

  if (authErrors.length > 0) {
    await failWithScreenshot(
      page,
      "timeline-search-auth",
      `Auth failures while searching: ${authErrors.join(", ")}`,
    );
  }
  if (serverErrors.length > 0) {
    await failWithScreenshot(
      page,
      "timeline-search-500",
      `Server errors while searching: ${serverErrors.join(", ")}`,
    );
  }
  if (consoleErrors.length > 0) {
    await failWithScreenshot(
      page,
      "timeline-search-console",
      `JS errors while searching: ${consoleErrors.join(" | ")}`,
    );
  }

  await page.close();
});

// ---------------------------------------------------------------------------
// Test 7: Recall finds owned transcript content through browser authentication
// ---------------------------------------------------------------------------

test("browser recall renders the owned transcript match", async ({
  context,
  hostedQaTranscript,
}) => {
  test.setTimeout(45_000);

  const page = await context.newPage();
  await scopeTimelineToOwnedProject(page, hostedQaTranscript.project);
  await page.goto("/timeline", { waitUntil: "domcontentloaded" });
  await waitForLivePageReady(
    page,
    "timeline-recall-not-ready",
    "Timeline never became interactive before opening the recall panel.",
  );

  // Wait for toolbar
  await page.locator(".sessions-toolbar").waitFor({ timeout: 10_000 });

  // Recall toggle button must exist
  const recallToggle = page.getByTestId("recall-toggle");
  await expect(recallToggle).toBeVisible();

  // Open the recall panel
  await recallToggle.click();

  // Recall panel should appear with search input
  const recallPanel = page.getByTestId("recall-panel");
  await recallPanel.waitFor({ timeout: 5_000 });
  await expect(recallPanel).toBeVisible();

  // Search input must be present and focusable
  const input = page.getByTestId("recall-search-input");
  await expect(input).toBeVisible();
  await expect(input).toBeEnabled();
  const responsePromise = page.waitForResponse((response) => {
    const url = new URL(response.url());
    return (
      url.pathname === "/api/timeline/recall" &&
      url.searchParams.get("query") === hostedQaTranscript.searchText
    );
  });
  await input.fill(hostedQaTranscript.searchText);
  const response = await responsePromise;
  expect(response.ok(), `Browser recall returned ${response.status()}`).toBe(
    true,
  );
  const ownedCard = page.getByTestId("recall-card").filter({
    has: page.locator(`a[href*="/timeline/${hostedQaTranscript.sessionId}"]`),
    hasText: hostedQaTranscript.assistantText,
  });
  await expect(ownedCard).toBeVisible({ timeout: 25_000 });

  await page.close();
});
