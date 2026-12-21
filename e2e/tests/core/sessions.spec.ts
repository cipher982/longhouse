/**
 * Sessions Timeline E2E Tests
 *
 * Tests the agent sessions list and detail pages.
 * Note: These tests require sessions to be present in the database.
 * In a fresh test DB, the empty state will be shown.
 */

import { randomUUID } from "crypto";
import type { APIRequestContext } from "@playwright/test";
import { test, expect, type Page } from "../fixtures";
import { ingestStorageV2Session } from "../storage-v2-fixtures";

async function ensureDemoProviders(
  page: Page,
  request: APIRequestContext,
): Promise<void> {
  // Filter controls intentionally disappear on the real empty state. Seed the
  // minimum product data this UI contract needs through storage-v2. Reuse the
  // shared fixture once it exists: repeatedly appending throwaway sessions
  // creates a search-projector backlog that has nothing to do with filtering.
  const filtersResponse = await request.get(
    "/api/timeline/filters?days_back=90",
  );
  const filters = filtersResponse.ok() ? await filtersResponse.json() : null;
  const hasClaude =
    Array.isArray(filters?.providers) && filters.providers.includes("claude");
  if (!hasClaude) {
    await ingestSession(request, {
      provider: "claude",
      project: `filter-controls-${randomUUID().slice(0, 8)}`,
      ended_at: null,
    });
    await page.reload({ waitUntil: "domcontentloaded" });
    await page.waitForSelector('[data-ready="true"]', { timeout: 10_000 });
  }

  // Open filter popover to check available providers
  const filterBtn = page.locator('button[aria-controls="filter-panel"]');
  if (await filterBtn.isVisible()) {
    const filterPanel = page.locator("#filter-panel");
    if (!(await filterPanel.isVisible().catch(() => false))) {
      await filterBtn.click();
    }
  }

  const claudeOption = page.locator(
    '[data-filter-section="provider"] [data-filter-option="claude"]',
  );
  await expect(claudeOption).toHaveCount(1, { timeout: 15000 });
}

async function ensureFilterPanelOpen(page: Page): Promise<void> {
  const filterPanel = page.locator("#filter-panel");
  if (!(await filterPanel.isVisible().catch(() => false))) {
    await page.locator('button[aria-controls="filter-panel"]').click();
    await expect(filterPanel).toBeVisible({ timeout: 5000 });
  }
}

async function gotoTimelineReady(
  page: Page,
  path = "/timeline",
): Promise<void> {
  await page.goto(path, { waitUntil: "domcontentloaded" });
  await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });
}

async function ingestSession(
  request: APIRequestContext,
  overrides: Partial<{
    id: string;
    provider: string;
    project: string;
    environment: string;
    device_id: string;
    provider_session_id: string;
    thread_root_session_id: string;
    continued_from_session_id: string;
    continuation_kind: string;
    origin_label: string;
    branched_from_event_id: number;
    started_at: string;
    ended_at: string | null;
    agents_token: string;
    events: Array<{
      role: string;
      content_text: string;
      timestamp: string;
      source_path: string;
      source_offset: number;
    }>;
  }> = {},
): Promise<string> {
  const sessionId = overrides.id || randomUUID();
  const timestamp = overrides.started_at || new Date().toISOString();

  await ingestStorageV2Session(request, {
    sessionId,
    provider: overrides.provider || "claude",
    environment: overrides.environment || "e2e-machine",
    project: overrides.project || "sessions-e2e",
    cwd: "/tmp",
    providerSessionId:
      overrides.provider_session_id || `claude-session-${sessionId}`,
    startedAt: timestamp,
    endedAt: overrides.ended_at === undefined ? timestamp : overrides.ended_at,
    agentsToken: overrides.agents_token,
    events: overrides.events || [
      {
        role: "user",
        content_text: "hello",
        timestamp,
      },
    ],
  });
  // Storage-v2 accepts the envelope before the catalog projector necessarily
  // exposes the session. Most tests navigate immediately, and route handlers
  // that decorate the workspace response cannot safely consume a transient
  // 404. Return only once the canonical detail surface owns this session.
  await expect
    .poll(
      async () => {
        const response = await request.get(
          `/api/timeline/sessions/${sessionId}/workspace?limit=1`,
        );
        if (!response.ok()) return false;
        const body = await response.json();
        return body.session?.id === sessionId && !!body.session?.session_state;
      },
      { timeout: 30_000 },
    )
    .toBe(true);
  return sessionId;
}

async function enrollTestMachine(
  request: APIRequestContext,
  deviceId: string,
): Promise<string> {
  const response = await request.post("/api/devices/tokens", {
    data: { device_id: deviceId },
  });
  expect(response.ok()).toBe(true);
  const payload = await response.json();
  expect(typeof payload.token).toBe("string");
  return payload.token;
}

async function ingestRuntimeEvents(
  request: APIRequestContext,
  events: Array<{
    session_id: string;
    provider?: string;
    device_id?: string;
    source: string;
    kind:
      | "phase_signal"
      | "progress_signal"
      | "terminal_signal"
      | "binding_signal";
    phase?: string;
    tool_name?: string;
    occurred_at: string;
    freshness_ms?: number;
    dedupe_key: string;
    payload?: Record<string, unknown>;
    runtime_key?: string;
  }>,
): Promise<void> {
  const response = await request.post("/api/agents/runtime/events/batch", {
    data: {
      events: events.map((event) => ({
        runtime_key:
          event.runtime_key ||
          `${event.provider || "claude"}:${event.session_id}`,
        provider: event.provider || "claude",
        payload: {},
        ...event,
      })),
    },
  });

  expect(
    response.ok(),
    `runtime ingest failed: ${response.status()} ${await response.text()}`,
  ).toBe(true);
}

async function waitForLexicalSearch(
  request: APIRequestContext,
  query: string,
  sessionId: string,
  project?: string,
): Promise<void> {
  await expect
    .poll(
      async () => {
        const params = new URLSearchParams({
          query,
          mode: "lexical",
          limit: "100",
        });
        if (project) params.set("project", project);
        const response = await request.get(`/api/timeline/sessions?${params}`);
        if (!response.ok()) return null;
        const body = await response.json();
        const card = body.sessions?.find(
          (candidate: { head?: { id?: string } }) =>
            candidate.head?.id === sessionId,
        );
        return card?.head?.match_event_id ?? null;
      },
      { timeout: 30_000 },
    )
    .not.toBeNull();
}

test.describe("Sessions Page", () => {
  test("Sessions tab renders and shows list or empty state", async ({
    page,
  }) => {
    // Navigate to timeline (sessions)
    await page.goto("/timeline", { waitUntil: "domcontentloaded" });

    // Wait for page to be ready
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });

    // The header nav should be visible with Sessions tab
    await expect(page.locator(".header-nav")).toBeVisible();
    await expect(page.locator('.nav-tab:has-text("Timeline")')).toBeVisible();

    // Should show either sessions list or hero empty state
    const hasSessions = (await page.getByTestId("session-row").count()) > 0;
    const hasHeroEmpty = await page.locator(".sessions-hero-empty").isVisible();

    expect(hasSessions || hasHeroEmpty).toBe(true);
  });

  test("Filter bar is visible and interactive", async ({ page, request }) => {
    await page.goto("/timeline", { waitUntil: "domcontentloaded" });
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });

    // Seed demos first so toolbar is visible (hero state has no toolbar)
    await ensureDemoProviders(page, request);

    // Toolbar should be visible
    const toolbar = page.locator(".sessions-toolbar");
    await expect(toolbar).toBeVisible();

    // Search input should be present on the toolbar
    await expect(toolbar.locator('input[type="search"]')).toBeVisible();

    // Filter toggle should be present
    await expect(
      page.locator('button[aria-controls="filter-panel"]'),
    ).toBeVisible();

    // Filter popover should be open (ensureDemoProviders opened it)
    const filterPanel = page.locator("#filter-panel");
    await expect(filterPanel).toBeVisible();
    await expect(
      filterPanel.locator("[data-filter-section]").first(),
    ).toBeVisible();
  });

  test("Filter by provider updates URL", async ({ page, request }) => {
    await page.goto("/timeline");
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });

    await ensureDemoProviders(page, request);
    const claudeBtn = page.locator(
      '[data-filter-section="provider"] [data-filter-option="claude"]',
    );
    await claudeBtn.click();

    // URL should update with provider param
    await expect(page).toHaveURL(/provider=claude/);
  });

  test("Search input triggers debounced query", async ({ page, request }) => {
    await page.goto("/timeline");
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });

    // Seed demo data if empty so the toolbar (with the search input) renders.
    await ensureDemoProviders(page, request);

    // Type in search
    const searchInput = page.locator('input[type="search"]');
    await searchInput.fill("test query");

    // URL should include query param (auto-polls for debounce)
    await expect(page).toHaveURL(/query=test\+query|query=test%20query/);
  });

  test("Search results show snippet and jump to matching event", async ({
    page,
    request,
  }) => {
    const sessionId = randomUUID();
    const timestamp = new Date().toISOString();
    const magicToken = "krypton-needle";

    await ingestSession(request, {
      id: sessionId,
      provider: "claude",
      environment: "development",
      project: "fts-e2e",
      started_at: timestamp,
      events: [
        {
          role: "user",
          content_text: `Find ${magicToken} in this session`,
          timestamp,
          source_path: "/tmp/session.jsonl",
          source_offset: 0,
        },
      ],
    });
    await waitForLexicalSearch(request, magicToken, sessionId);

    await page.goto("/timeline", { waitUntil: "domcontentloaded" });
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });

    const searchInput = page.locator('input[type="search"]');
    await searchInput.fill(magicToken);
    await expect(page).toHaveURL(new RegExp(`query=${magicToken}`));

    // Fresh ingest lands on the working-set shelf (flat, no repo header).
    const sessionRow = page
      .locator(`[data-testid="session-row"][data-session-id="${sessionId}"]`)
      .first();
    await expect(sessionRow).toBeVisible();

    const snippet = sessionRow.getByTestId("session-row-snippet");
    await expect(snippet).toContainText(magicToken);
    await expect(snippet.locator("mark.search-highlight")).toBeVisible();

    await sessionRow.click();

    await expect(page).toHaveURL(
      new RegExp(`/timeline/${sessionId}.*event_id=`),
    );
    await page.waitForSelector('body[data-ready="true"]', { timeout: 10000 });
    const highlight = page.locator(".event-highlight");
    const highlightedCount = await highlight.count();
    if (highlightedCount > 0) {
      await expect(highlight).toContainText(magicToken, { timeout: 15000 });
    } else {
      const matchedEvent = page
        .getByTestId("session-timeline-row")
        .filter({ hasText: magicToken })
        .first();
      await expect(matchedEvent).toBeVisible({ timeout: 15000 });
    }
  });

  test("Agents sessions search returns the session its words came from", async ({
    request,
  }) => {
    // The machine-facing list (GET /api/agents/sessions?query=), which Hosted
    // Live QA and `longhouse-server recall` read: search hits are read back
    // from the catalog, and a failed read used to answer an empty list.
    const suffix = randomUUID().slice(0, 8);
    const words = `agents-search-${suffix}`;
    const now = new Date().toISOString();
    const sessionId = await ingestSession(request, {
      project: `agents-search-${suffix}`,
      started_at: now,
      ended_at: now,
      events: [
        {
          role: "user",
          content_text: `please look into ${words}`,
          timestamp: now,
          source_path: "/tmp/agents-search.jsonl",
          source_offset: 0,
        },
        {
          role: "assistant",
          content_text: `looked into ${words}`,
          timestamp: now,
          source_path: "/tmp/agents-search.jsonl",
          source_offset: 1,
        },
      ],
    });

    const params = new URLSearchParams({
      query: words,
      include_test: "true",
      include_automation: "true",
      limit: "10",
    });
    await expect
      .poll(
        async () => {
          const response = await request.get(`/api/agents/sessions?${params}`);
          expect(response.status(), await response.text()).toBe(200);
          const body = await response.json();
          return (body.sessions ?? []).map((s: { id?: string }) => s.id);
        },
        { timeout: 20_000, intervals: [500, 1_000, 2_000] },
      )
      .toContain(sessionId);
  });

  test("Lexical timeline search preserves a project filter and opens the matched session", async ({
    page,
    request,
  }) => {
    const suffix = randomUUID().slice(0, 8);
    const project = `thread-search-${suffix}`;
    const magicToken = `older-hit-${suffix}`;
    const rootTimestamp = new Date(
      Date.now() - 2 * 60 * 60 * 1000,
    ).toISOString();

    const rootId = await ingestSession(request, {
      project,
      started_at: rootTimestamp,
      ended_at: rootTimestamp,
      events: [
        {
          role: "user",
          content_text: `Need to inspect ${magicToken} from the older continuation`,
          timestamp: rootTimestamp,
          source_path: "/tmp/thread-search-root.jsonl",
          source_offset: 0,
        },
      ],
    });

    await waitForLexicalSearch(request, magicToken, rootId, project);

    await page.goto(`/timeline?project=${project}`);
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });

    const searchInput = page.locator('input[type="search"]');
    const searchResponsePromise = page.waitForResponse((response) => {
      const url = new URL(response.url());
      return (
        url.pathname === "/api/timeline/sessions" &&
        url.searchParams.get("query") === magicToken &&
        response.ok()
      );
    });
    await searchInput.fill(magicToken);
    await expect(page).toHaveURL(new RegExp(`query=${magicToken}`));
    const searchResponse = await searchResponsePromise;
    const searchPayload = await searchResponse.json();
    expect(
      searchPayload.sessions?.[0]?.head?.match_event_id ??
        searchPayload.sessions?.[0]?.match_event_id,
    ).toBeTruthy();
    await expect(page.getByText("1 result", { exact: true })).toBeVisible();

    const rows = page.getByTestId("session-row");
    await expect(rows).toHaveCount(1);

    const sessionRow = rows.first();
    await expect(sessionRow).toHaveAttribute("data-thread-id", rootId);
    await expect(sessionRow).toHaveAttribute("data-session-id", rootId);
    await expect(sessionRow).toContainText(magicToken);

    await sessionRow.click();

    await expect(page).toHaveURL(new RegExp(`/timeline/${rootId}.*event_id=`));
    await page.waitForSelector('body[data-ready="true"]', { timeout: 10000 });
    const matchedEvent = page
      .getByTestId("session-timeline-row")
      .filter({ hasText: magicToken })
      .first();
    await expect(matchedEvent).toBeVisible({ timeout: 15000 });
  });

  test.skip("Query grouping keeps one honest thread card when multiple raw matches exist", async ({
    page,
    request,
  }) => {
    // Lineage-based thread grouping (thread_root_session_id /
    // continued_from_session_id) was removed by the session identity
    // cleanup. Each session is now its own thread root, so a query that
    // matches two raw sessions in the same logical thread legitimately
    // surfaces two timeline cards.
    const suffix = randomUUID().slice(0, 8);
    const project = `thread-query-group-${suffix}`;
    const token = `grouped-hit-${suffix}`;
    const rootTimestamp = new Date(
      Date.now() - 3 * 60 * 60 * 1000,
    ).toISOString();
    const matchedTimestamp = new Date(
      Date.now() - 2 * 60 * 60 * 1000,
    ).toISOString();
    const headTimestamp = new Date(Date.now() - 60 * 60 * 1000).toISOString();
    const runtimeTimestamp = new Date().toISOString();

    const rootId = await ingestSession(request, {
      project,
      started_at: rootTimestamp,
      ended_at: rootTimestamp,
      events: [
        {
          role: "user",
          content_text: `Older thread root also mentions ${token} once`,
          timestamp: rootTimestamp,
          source_path: "/tmp/thread-query-group-root.jsonl",
          source_offset: 0,
        },
      ],
    });

    const matchedId = await ingestSession(request, {
      project,
      started_at: matchedTimestamp,
      ended_at: null,
      thread_root_session_id: rootId,
      continued_from_session_id: rootId,
      events: [
        {
          role: "user",
          content_text: `Matched continuation repeats ${token} and should own the query card`,
          timestamp: matchedTimestamp,
          source_path: "/tmp/thread-query-group-match.jsonl",
          source_offset: 0,
        },
      ],
    });

    await ingestRuntimeEvents(request, [
      {
        session_id: matchedId,
        source: "managed_local_transport",
        kind: "phase_signal",
        phase: "running",
        tool_name: "pytest",
        occurred_at: runtimeTimestamp,
        freshness_ms: 60_000,
        dedupe_key: `running-${matchedId}`,
      },
    ]);

    await ingestSession(request, {
      project,
      started_at: headTimestamp,
      ended_at: headTimestamp,
      thread_root_session_id: rootId,
      continued_from_session_id: matchedId,
      events: [
        {
          role: "user",
          content_text:
            "Newest writable head is just housekeeping without the search token",
          timestamp: headTimestamp,
          source_path: "/tmp/thread-query-group-head.jsonl",
          source_offset: 0,
        },
      ],
    });

    await page.goto(`/timeline?project=${project}&sort=recency`);
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });

    const searchInput = page.locator('input[type="search"]');
    const queryResponsePromise = page.waitForResponse((response) => {
      const url = response.url();
      return (
        response.request().method() === "GET" &&
        url.includes("/api/timeline/sessions?") &&
        url.includes(`project=${project}`) &&
        url.includes(`query=${token}`)
      );
    });

    await searchInput.fill(token);
    await expect(page).toHaveURL(new RegExp(`query=${token}`));

    const queryResponse = await queryResponsePromise;
    expect(queryResponse.ok()).toBe(true);
    const queryPayload = await queryResponse.json();
    expect(queryPayload.total).toBe(2);
    expect(queryPayload.sessions).toHaveLength(2);

    const rows = page.getByTestId("session-row");
    await expect(rows).toHaveCount(1);

    const row = rows.first();
    await expect(row).toHaveAttribute("data-thread-id", rootId);
    await expect(row).toHaveAttribute("data-session-id", matchedId);
    await expect(row.getByTestId("session-row-snippet")).toContainText(token);
    await expect(row).toContainText("Using Pytest");
    await expect(row).toHaveAttribute("data-status", "running");
    await expect(row).not.toContainText(
      "Newest writable head is just housekeeping without the search token",
    );

    await row.click();
    await expect(page).toHaveURL(
      new RegExp(`/timeline/${matchedId}.*event_id=`),
    );
    await expect(
      page
        .getByTestId("session-timeline-row")
        .filter({ hasText: token })
        .first(),
    ).toBeVisible({ timeout: 15000 });
  });

  test("Clear filters button removes all filters", async ({ page }) => {
    // Navigate with pre-set filters — filtersOpen auto-opens from URL params
    await page.goto("/timeline?provider=claude&project=zerg");
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });

    // Clear button should be visible
    const clearButton = page.getByRole("button", {
      name: "Clear",
      exact: true,
    });
    await expect(clearButton).toBeVisible();

    // Click clear
    await clearButton.click();

    // URL should no longer have filter params
    await expect(page).toHaveURL("/timeline");
  });

  test("Archive E2E does not promote legacy runtime signals to canonical activity", async ({
    page,
    request,
  }) => {
    const suffix = randomUUID().slice(0, 8);
    const project = `runtime-states-${suffix}`;
    const now = Date.now();

    const runningTimestamp = new Date(now - 60_000).toISOString();
    const needsUserTimestamp = new Date(now - 50_000).toISOString();
    const inferredTimestamp = new Date(now - 40_000).toISOString();

    const runningId = await ingestSession(request, {
      project,
      started_at: runningTimestamp,
      ended_at: null,
      events: [
        {
          role: "user",
          content_text: `running-state-${suffix}`,
          timestamp: runningTimestamp,
          source_path: "/tmp/runtime-running.jsonl",
          source_offset: 0,
        },
      ],
    });

    const needsUserId = await ingestSession(request, {
      project,
      started_at: needsUserTimestamp,
      ended_at: null,
      events: [
        {
          role: "user",
          content_text: `needs-user-state-${suffix}`,
          timestamp: needsUserTimestamp,
          source_path: "/tmp/runtime-needs-user.jsonl",
          source_offset: 0,
        },
      ],
    });

    const inferredId = await ingestSession(request, {
      project,
      started_at: inferredTimestamp,
      ended_at: null,
      events: [
        {
          role: "user",
          content_text: `inferred-state-${suffix}`,
          timestamp: inferredTimestamp,
          source_path: "/tmp/runtime-inferred.jsonl",
          source_offset: 0,
        },
      ],
    });

    await ingestRuntimeEvents(request, [
      {
        session_id: runningId,
        source: "e2e",
        kind: "phase_signal",
        phase: "running",
        tool_name: "bash",
        occurred_at: new Date(now - 5_000).toISOString(),
        freshness_ms: 600_000,
        dedupe_key: `running-${suffix}`,
      },
      {
        session_id: needsUserId,
        source: "e2e",
        kind: "phase_signal",
        phase: "needs_user",
        occurred_at: new Date(now - 4_000).toISOString(),
        freshness_ms: 86_400_000,
        dedupe_key: `needs-user-${suffix}`,
      },
      {
        session_id: inferredId,
        source: "e2e",
        kind: "progress_signal",
        occurred_at: new Date(now - 3_000).toISOString(),
        dedupe_key: `progress-${suffix}`,
        payload: { progress_kind: "assistant_message" },
      },
    ]);
    const heartbeat = await request.post("/api/agents/heartbeat", {
      data: {
        version: "e2e",
        daemon_pid: 123,
        unmanaged_session_bindings: [
          {
            machine_id: `e2e-machine-${suffix}`,
            provider: "claude",
            provider_session_id: `claude-session-${needsUserId}`,
            source_path: "/tmp/runtime-needs-user.jsonl",
            pid: 4321,
            process_start_time: new Date(now - 60_000).toISOString(),
            cwd: "/tmp",
            source_offset: 1,
            source_mtime: new Date(now - 4_000).toISOString(),
            observed_at: new Date(now - 4_000).toISOString(),
          },
        ],
      },
    });
    expect(
      heartbeat.status(),
      `heartbeat failed: ${heartbeat.status()} ${await heartbeat.text()}`,
    ).toBe(204);

    await page.goto(`/timeline?project=${project}`);
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });

    const runningRow = page
      .getByTestId("session-row")
      .filter({ hasText: `running-state-${suffix}` })
      .first();
    await expect(runningRow).toBeVisible();
    await expect(runningRow).toHaveAttribute("data-status", "inactive");

    const needsUserRow = page
      .getByTestId("session-row")
      .filter({ hasText: `needs-user-state-${suffix}` })
      .first();
    await expect(needsUserRow).toBeVisible();
    await expect(needsUserRow).toHaveAttribute("data-status", "inactive");

    const inferredRow = page
      .getByTestId("session-row")
      .filter({ hasText: `inferred-state-${suffix}` })
      .first();
    await expect(inferredRow).toBeVisible();
    await expect(inferredRow).toHaveAttribute("data-status", "inactive");
  });

  test("Timeline live stream reconciles a visible card without duplication", async ({
    page,
    request,
  }) => {
    const suffix = randomUUID().slice(0, 8);
    const project = `runtime-stream-${suffix}`;
    const now = Date.now();

    const olderTimestamp = new Date(now - 5 * 60_000).toISOString();
    const recentTimestamp = new Date(now - 60_000).toISOString();

    const olderId = await ingestSession(request, {
      project,
      started_at: olderTimestamp,
      ended_at: null,
      events: [
        {
          role: "user",
          content_text: `older-stream-session-${suffix}`,
          timestamp: olderTimestamp,
          source_path: "/tmp/runtime-old.jsonl",
          source_offset: 0,
        },
      ],
    });

    const recentId = await ingestSession(request, {
      project,
      started_at: recentTimestamp,
      ended_at: null,
      events: [
        {
          role: "user",
          content_text: `recent-stream-session-${suffix}`,
          timestamp: recentTimestamp,
          source_path: "/tmp/runtime-recent.jsonl",
          source_offset: 0,
        },
      ],
    });

    await page.addInitScript(() => {
      const NativeEventSource = window.EventSource;
      const sessionIds: string[] = [];
      (
        window as typeof window & {
          __timelineSessionUpserts?: string[];
          __timelineStreamOpen?: boolean;
        }
      ).__timelineSessionUpserts = sessionIds;
      (
        window as typeof window & { __timelineStreamOpen?: boolean }
      ).__timelineStreamOpen = false;
      window.EventSource = class ObservedEventSource extends NativeEventSource {
        constructor(url: string | URL, init?: EventSourceInit) {
          super(url, init);
          this.addEventListener("open", () => {
            (
              window as typeof window & { __timelineStreamOpen?: boolean }
            ).__timelineStreamOpen = true;
          });
          this.addEventListener("session_upsert", (event) => {
            const payload = JSON.parse((event as MessageEvent).data);
            const sessionId = payload?.session?.head?.id;
            if (typeof sessionId === "string") sessionIds.push(sessionId);
          });
        }
      };
    });

    await page.goto(`/timeline?project=${project}`);
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });
    await page.waitForFunction(
      () =>
        (window as typeof window & { __timelineStreamOpen?: boolean })
          .__timelineStreamOpen === true,
      undefined,
      { timeout: 10_000 },
    );

    const rows = page.getByTestId("session-row");
    const olderRow = page.locator(
      `[data-testid="session-row"][data-session-id="${olderId}"]`,
    );
    const recentRow = page.locator(
      `[data-testid="session-row"][data-session-id="${recentId}"]`,
    );

    // Initial order is by start time desc — recent first.
    await expect(rows.first()).toHaveAttribute("data-session-id", recentId);
    await expect(olderRow).toBeVisible();
    await expect(olderRow).toContainText(`older-stream-session-${suffix}`);
    await expect(recentRow).toBeVisible();
    await expect(recentRow).toContainText(`recent-stream-session-${suffix}`);

    await ingestSession(request, {
      id: olderId,
      project,
      started_at: olderTimestamp,
      ended_at: null,
      events: [
        {
          role: "assistant",
          content_text: `older-stream-update-${suffix}`,
          timestamp: new Date().toISOString(),
          source_path: "/tmp/runtime-old.jsonl",
          source_offset: 1,
        },
      ],
    });

    await page.waitForFunction(
      (sessionId) =>
        (
          window as typeof window & { __timelineSessionUpserts?: string[] }
        ).__timelineSessionUpserts?.includes(sessionId),
      olderId,
      { timeout: 15_000 },
    );

    // The stream reconciles an append without duplicating the row. Order stays
    // anchored to start time: no jitter.
    await expect(olderRow).toHaveAttribute("data-status", "inactive");
    await expect(olderRow).toHaveAttribute("data-closed", "false");
    await expect(olderRow).toHaveCount(1);
    await expect(recentRow).toHaveCount(1);
    await expect(rows.first()).toHaveAttribute("data-session-id", recentId);
    await expect(rows.nth(1)).toHaveAttribute("data-session-id", olderId);
  });

  test("Session rail drops a session hidden elsewhere without polling", async ({
    page,
    request,
  }) => {
    // The rail beside an open session used to poll every 30-120s, so a
    // session closed or hidden elsewhere stayed listed for minutes.
    await page.setViewportSize({ width: 1600, height: 1000 });
    const suffix = randomUUID().slice(0, 8);
    const project = `rail-stream-${suffix}`;
    const now = new Date().toISOString();
    const session = (text: string) => ({
      project,
      started_at: now,
      ended_at: null,
      events: [
        {
          role: "user",
          content_text: text,
          timestamp: now,
          source_path: `/tmp/${text}.jsonl`,
          source_offset: 0,
        },
      ],
    });
    const openId = await ingestSession(request, session(`rail-open-${suffix}`));
    const otherId = await ingestSession(request, session(`rail-other-${suffix}`));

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
      if (url.pathname === "/api/timeline/sessions") listReads.push(url.search);
    });

    await page.goto(`/timeline/${openId}`);
    const otherRow = page.locator(
      `[data-testid="session-rail-row"][data-session-id="${otherId}"]`,
    );
    await expect(otherRow).toBeVisible({ timeout: 15_000 });
    await page.waitForFunction(
      () => (window as typeof window & { __railStreamOpen?: boolean }).__railStreamOpen === true,
      undefined,
      { timeout: 10_000 },
    );

    const readsBeforeHide = listReads.length;
    const hidden = await request.patch(
      `/api/agents/sessions/${otherId}/preferences`,
      { data: { hidden: true } },
    );
    expect(hidden.ok()).toBe(true);

    await expect(otherRow).toHaveCount(0, { timeout: 5_000 });
    // Pushed, not re-read: the list was not fetched again.
    expect(listReads.length).toBe(readsBeforeHide);
  });

  test("Switching back to a session paints rows it wrote while another was open", async ({
    page,
    request,
  }) => {
    // Switching used to paint the session as it was when last open, then
    // read and redraw it. A listed session is now followed in the background,
    // so switching back paints its current rows without reading them.
    await page.setViewportSize({ width: 1600, height: 1000 });
    const suffix = randomUUID().slice(0, 8);
    const project = `rail-follow-${suffix}`;
    const at = (offsetSeconds: number) => new Date(Date.now() + offsetSeconds * 1000).toISOString();
    const event = (text: string, timestamp: string) => ({
      role: "assistant",
      content_text: text,
      timestamp,
      source_path: `/tmp/${project}.jsonl`,
      source_offset: 0,
    });
    // Codex, not Claude: a Claude session is rewritten again by the semantic
    // projector some time after ingest (a revision move with no new rows,
    // backend-tested in test_semantic_v2_projector.py). Under a busy suite
    // that lands after any settle window and makes the page's read legitimate.
    const provider = "codex";
    const firstText = `follow-a-first-${suffix}`;
    const laterText = `follow-a-later-${suffix}`;
    const otherText = `follow-b-${suffix}`;
    const aId = randomUUID();
    await ingestSession(request, {
      id: aId,
      provider,
      project,
      started_at: at(0),
      ended_at: null,
      events: [{ ...event(firstText, at(0)), role: "user" }],
    });
    const bId = await ingestSession(request, {
      provider,
      project,
      started_at: at(1),
      ended_at: null,
      events: [{ ...event(otherText, at(1)), role: "user" }],
    });

    const railRow = (id: string) =>
      page.locator(`[data-testid="session-rail-row"][data-session-id="${id}"]`);
    const transcript = page.getByTestId("session-timeline-list");
    await page.goto(`/timeline/${aId}`);
    await expect(transcript.getByText(firstText)).toBeVisible({ timeout: 15_000 });
    await expect(railRow(bId)).toBeVisible({ timeout: 15_000 });
    // The rail already shows B's title. Wait for B to own the live stream
    // before writing to A, or A can still receive its row as the open page.
    const bConnected = page.waitForResponse(
      (response) => new URL(response.url()).pathname === `/api/timeline/sessions/${bId}/workspace/stream` && response.ok(),
    );
    await railRow(bId).click();
    await expect(page).toHaveURL(new RegExp(`/timeline/${bId}`));
    await expect(transcript.getByText(otherText)).toBeVisible({ timeout: 15_000 });
    await bConnected;

    // A writes while B is open. The follower reads it once the rail's stream
    // reports A's new transcript revision. The revision keeps moving for a
    // moment after the write (the catalog finishing it), and the follower
    // reads a session at most once a second: wait until the list's revision
    // has settled and the follower has read A at it.
    let followedRevision = -1;
    const aReadsInFlight = new Set<object>();
    const isARead = (pending: { url(): string }) =>
      new URL(pending.url()).pathname.startsWith(`/api/timeline/sessions/${aId}/`);
    page.on("request", (pending) => {
      if (isARead(pending)) aReadsInFlight.add(pending);
    });
    page.on("requestfinished", (done) => aReadsInFlight.delete(done));
    page.on("requestfailed", (done) => aReadsInFlight.delete(done));
    // Two animation frames: the effects and promise callbacks of what the page
    // already received have run, and any request they issued has reached this
    // test (the browser reports its events in order, before this resolves).
    const settleFrames = () =>
      page.evaluate(
        () => new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))),
      );
    page.on("response", async (response) => {
      const url = new URL(response.url());
      if (url.pathname !== `/api/timeline/sessions/${aId}/projection` || !response.ok()) return;
      const body = (await response.json().catch(() => null)) as { transcript_revision?: number } | null;
      followedRevision = Math.max(followedRevision, body?.transcript_revision ?? -1);
    });
    await ingestSession(request, {
      id: aId,
      provider,
      project,
      started_at: at(0),
      ended_at: null,
      events: [event(laterText, at(2))],
    });
    const listedRevision = async () => {
      const response = await request.get("/api/timeline/sessions?limit=50");
      const body = (await response.json()) as {
        sessions: { head: { id: string; session_state?: { transcript?: { transcript_revision?: number } } } }[];
      };
      return body.sessions.find((card) => card.head.id === aId)?.head.session_state?.transcript?.transcript_revision ?? null;
    };
    // Settled: the same revision on two polls 1.5 s apart.
    let previousListed: number | null = null;
    await expect
      .poll(
        async () => {
          const listed = await listedRevision();
          const settled = listed !== null && listed === previousListed;
          previousListed = listed;
          return settled && followedRevision >= (listed ?? Infinity);
        },
        { timeout: 30_000, intervals: [1_500] },
      )
      .toBe(true);
    // Let the read's rows land in the cache before switching: every read of A
    // has finished and the page has handled what it received.
    await expect.poll(() => aReadsInFlight.size, { timeout: 15_000 }).toBe(0);
    await settleFrames();

    const readsAfterSwitch: string[] = [];
    page.on("request", (pending) => {
      const url = new URL(pending.url());
      if (!url.pathname.startsWith(`/api/timeline/sessions/${aId}/`)) return;
      const transcriptRead =
        url.pathname.endsWith("/projection") ||
        (url.pathname.endsWith("/workspace") && url.searchParams.get("include_projection") !== "false");
      if (transcriptRead) readsAfterSwitch.push(`${url.pathname}${url.search}`);
    });
    await railRow(aId).click();
    await expect(page).toHaveURL(new RegExp(`/timeline/${aId}`));
    await expect(transcript.getByText(laterText)).toBeVisible({ timeout: 1_000 });
    // A read the switch starts is issued by the render that painted A or its
    // effects; both have run, and their requests have arrived, after two frames.
    await settleFrames();
    expect(readsAfterSwitch).toEqual([]);
  });
});

test.describe("Filter Chips and Popover", () => {
  test("selecting a filter creates a chip in the toolbar", async ({
    page,
    request,
  }) => {
    await gotoTimelineReady(page);
    await ensureDemoProviders(page, request);

    // Select provider filter via popover
    await page
      .locator('[data-filter-section="provider"] [data-filter-option="claude"]')
      .click();

    // Chip should appear in the toolbar
    const chip = page.locator(".sessions-filter-chip", { hasText: "claude" });
    await expect(chip).toBeVisible();
  });

  test("dismissing a chip clears the filter and removes the chip", async ({
    page,
  }) => {
    await gotoTimelineReady(page, "/timeline?provider=claude");

    // Chip should be visible
    const chip = page.locator(".sessions-filter-chip", { hasText: "claude" });
    await expect(chip).toBeVisible();

    // Click the dismiss button
    await chip.locator(".sessions-filter-chip-dismiss").click();

    // Chip should be gone and URL cleared
    await expect(chip).toHaveCount(0);
    await expect(page).toHaveURL("/timeline");
  });

  test("multiple active filters show multiple chips", async ({
    page,
    request,
  }) => {
    const machineName = `e2e-multichip-${randomUUID().slice(0, 8)}`;
    const machineToken = await enrollTestMachine(request, machineName);
    await ingestSession(request, {
      environment: machineName,
      device_id: machineName,
      agents_token: machineToken,
      project: "multichip-e2e",
      provider: "claude",
    });

    await gotoTimelineReady(page);
    await ensureDemoProviders(page, request);

    // Select provider
    await page
      .locator('[data-filter-section="provider"] [data-filter-option="claude"]')
      .click();

    // Open popover again to select machine
    await ensureFilterPanelOpen(page);
    const machineBtn = page.locator(
      `[data-filter-section="machine"] [data-filter-option="${machineName}"]`,
    );
    await expect(machineBtn).toHaveCount(1, { timeout: 8000 });
    await machineBtn.click();

    // Both chips should be visible
    await expect(
      page.locator(".sessions-filter-chip", { hasText: "claude" }),
    ).toBeVisible();
    await expect(
      page.locator(".sessions-filter-chip", { hasText: machineName }),
    ).toBeVisible();

    // URL should have both params
    await expect(page).toHaveURL(/provider=claude/);
    await expect(page).toHaveURL(new RegExp(`device_id=${machineName}`));
  });

  test("Escape closes the filter popover", async ({ page, request }) => {
    await gotoTimelineReady(page);
    await ensureDemoProviders(page, request);

    // Popover is open (ensureDemoProviders opened it)
    await expect(page.locator("#filter-panel")).toBeVisible();

    // Press Escape
    await page.keyboard.press("Escape");

    await expect(page.locator("#filter-panel")).toHaveCount(0);
  });

  test("clicking outside the popover closes it", async ({ page, request }) => {
    await gotoTimelineReady(page);
    await ensureDemoProviders(page, request);

    await expect(page.locator("#filter-panel")).toBeVisible();

    // Click the page body outside the popover to dismiss it
    await page.mouse.click(10, 10);

    await expect(page.locator("#filter-panel")).toHaveCount(0);
  });

  test("non-default days filter creates a chip", async ({ page, request }) => {
    await gotoTimelineReady(page);
    await ensureDemoProviders(page, request);

    // Select 30d in the popover
    const days30 = page.locator(
      '[data-filter-section="time"] [data-filter-option="30d"]',
    );
    await days30.scrollIntoViewIfNeeded();
    await days30.evaluate((el) => {
      (el as HTMLButtonElement).click();
    });

    // Chip should appear
    const chip = page.locator(".sessions-filter-chip", { hasText: "30d" });
    await expect(chip).toBeVisible();

    // URL should update
    await expect(page).toHaveURL(/days_back=30/);
  });

  test("filter button badge shows active filter count", async ({ page }) => {
    await gotoTimelineReady(page, "/timeline?provider=claude&days_back=30");

    // Filter button badge should show 2
    const badge = page.locator(
      'button[aria-controls="filter-panel"] .sessions-filter-badge',
    );
    await expect(badge).toBeVisible();
    await expect(badge).toHaveText("2");
  });
});

test.describe("Session Detail Page", () => {
  test("Shows error for invalid session ID", async ({ page }) => {
    // Navigate to a non-existent session
    await page.goto("/timeline/00000000-0000-0000-0000-000000000000");
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });

    // Should show error state
    await expect(page.locator(".ui-empty-state")).toBeVisible();
    await expect(page.locator("text=Couldn't open this session")).toBeVisible();

    // Back button should be visible
    const backButton = page.locator('button:has-text("Back")');
    await expect(backButton).toBeVisible();
  });

  test("Back button navigates to sessions list", async ({ page }) => {
    // Navigate to invalid session to get error state
    await page.goto("/timeline/00000000-0000-0000-0000-000000000000");
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });

    // Click back button
    await page.locator('button:has-text("Back")').click();

    // Should be back on sessions list
    await expect(page).toHaveURL("/timeline");
  });

  test("Managed-local session detail keeps the composer locked from dispatch through ack", async ({
    page,
    request,
  }) => {
    const sessionId = await ingestSession(request, {
      provider: "codex",
      project: `managed-local-detail-${randomUUID().slice(0, 8)}`,
    });

    let chatRequests = 0;
    let workspaceRequests = 0;
    let lockRequests = 0;
    let lockState = {
      locked: false,
      holder: null as string | null,
      time_remaining_seconds: null as number | null,
      fork_available: false,
    };

    try {
      await page.route(
        new RegExp(
          String.raw`/api/timeline/sessions/${sessionId}/workspace(?:\?.*)?$`,
        ),
        async (route) => {
          workspaceRequests += 1;
          const response = await route.fetch();
          const payload = await response.json();
          const managedSessionFields = {
            execution_home: "managed_local",
            managed_transport: "codex_app_server",
            device_id: "Cinder",
            managed_session_name: "lh-codex-managed-local-e2e",
            continuation_kind: "local",
            origin_label: "Cinder",
          };
          const managedCapabilities = {
            live_control_available: true,
            cloud_branch_available: false,
            host_reattach_available: true,
            reply_to_live_session_available: true,
          };
          const available = { state: "available" };
          const unavailable = { state: "unavailable", reason: "not_granted" };
          const managedSessionState = {
            ...payload.session.session_state,
            mode: "helm",
            disposition: { state: "open", closed_at: null },
            run: { lifecycle: "running" },
            control: {
              ownership: "owned",
              connection: "connected",
              actions: {
                send_input: available,
                interrupt: available,
                terminate: available,
                reattach: unavailable,
                resume: unavailable,
              },
            },
            presentation: {
              ...payload.session.session_state.presentation,
              access: {
                key: "live_control",
                label: "Live control",
                tone: "connected",
              },
            },
          };

          payload.session = {
            ...payload.session,
            ...managedSessionFields,
            capabilities: managedCapabilities,
            session_state: managedSessionState,
          };
          payload.thread = {
            ...payload.thread,
            head_session_id: sessionId,
            sessions: Array.isArray(payload.thread?.sessions)
              ? payload.thread.sessions.map((item: Record<string, unknown>) =>
                  item.id === sessionId
                    ? {
                        ...item,
                        ...managedSessionFields,
                        capabilities: managedCapabilities,
                        session_state: managedSessionState,
                      }
                    : item,
                )
              : payload.thread?.sessions,
          };

          await route.fulfill({
            response,
            json: payload,
          });
        },
      );

      await page.route(`**/api/sessions/${sessionId}/lock`, async (route) => {
        lockRequests += 1;
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify(lockState),
        });
      });

      await page.route(
        new RegExp(String.raw`/api/sessions/${sessionId}/input(?:\?.*)?$`),
        async (route) => {
          chatRequests += 1;
          expect(route.request().method()).toBe("POST");
          const requestBody = route.request().postDataJSON();
          expect(requestBody).toMatchObject({
            text: "Continue locally",
            intent: "auto",
          });
          await new Promise((resolve) => setTimeout(resolve, 1500));
          lockState = {
            locked: true,
            holder: "req-e2e",
            time_remaining_seconds: 295,
            fork_available: true,
          };
          // The client treats a send whose receipt does not echo its
          // idempotency key as unconfirmed, so the stub echoes it like the
          // Runtime Host does.
          await route.fulfill({
            status: 200,
            contentType: "application/json",
            body: JSON.stringify({
              outcome: "sent",
              input_id: 1,
              client_request_id: requestBody.client_request_id,
              intent: "auto",
              client_request_id: requestBody.client_request_id,
              queued: [],
            }),
          });
        },
      );

      // A pending send's receipt is read by request id until the projection
      // carries its input row; stub that read so it raises no network error.
      await page.route(
        new RegExp(String.raw`/api/sessions/${sessionId}/inputs(?:\?.*)?$`),
        async (route) => {
          await route.fulfill({
            status: 200,
            contentType: "application/json",
            body: JSON.stringify([]),
          });
        },
      );

      await page.goto(`/timeline/${sessionId}`, {
        waitUntil: "domcontentloaded",
      });
      await page.waitForSelector('body[data-ready="true"]', { timeout: 10000 });
      await expect
        .poll(() => workspaceRequests, { timeout: 10000 })
        .toBeGreaterThan(0);

      await expect(
        page.getByTestId("session-continuation-panel"),
      ).toBeVisible();

      const composer = page.locator(".session-chat-composer textarea");
      await expect(composer).toBeEnabled();
      await composer.fill("Continue locally");
      await page.getByRole("button", { name: "Send" }).click();

      // Composer should be disabled while the send is in flight
      await expect(composer).toBeDisabled({ timeout: 3000 });

      // After the send completes, the lock poll kicks in and keeps the composer locked
      await expect.poll(() => chatRequests, { timeout: 10000 }).toBe(1);
      await expect(composer).toBeDisabled();
      await expect
        .poll(() => lockRequests, { timeout: 10000 })
        .toBeGreaterThan(1);
    } finally {
      await page.unrouteAll({ behavior: "ignoreErrors" });
    }
  });

  test("scrolls from left and right gutters on timeline detail", async ({
    page,
    request,
  }) => {
    const sessionId = randomUUID();
    const now = Date.now();
    const events = Array.from({ length: 80 }, (_, idx) => {
      const timestamp = new Date(now + idx * 1000).toISOString();
      return {
        role: idx % 2 === 0 ? "user" : "assistant",
        content_text: `Scroll regression event ${idx + 1}`,
        timestamp,
        source_path: "/tmp/session.jsonl",
        source_offset: idx,
      };
    });

    await ingestSession(request, {
      id: sessionId,
      provider: "claude",
      environment: "development",
      project: "scroll-gutter-e2e",
      started_at: new Date(now).toISOString(),
      ended_at: new Date(now + 79_000).toISOString(),
      events,
    });

    await page.goto(`/timeline/${sessionId}`);
    await page.waitForSelector('body[data-ready="true"]', { timeout: 10000 });
    const timelineList = page.getByTestId("session-timeline-list");
    await expect(
      page.getByTestId("session-timeline-row").first(),
    ).toBeVisible();

    await expect(timelineList).toBeVisible();

    await timelineList.evaluate((el) => {
      el.scrollTop = 0;
    });
    await expect
      .poll(async () => timelineList.evaluate((el) => el.scrollTop))
      .toBeLessThan(20);

    const startTop = await timelineList.evaluate((el) => el.scrollTop);
    const box = await timelineList.boundingBox();
    expect(box).toBeTruthy();
    const paneHeight = box?.height ?? 0;
    const paneWidth = box?.width ?? 0;
    const gutterY = Math.max(40, Math.floor(paneHeight * 0.5));
    // The session rail changes the pane width; probe the actual gap instead
    // of a fixed percent that can land inside the reading column.
    const rowsBox = await page.locator(".timeline-pane__rows").boundingBox();
    expect(rowsBox).toBeTruthy();
    const leftGutterWidth = (rowsBox?.x ?? 0) - (box?.x ?? 0);
    const rightGutterWidth =
      (box?.x ?? 0) + paneWidth - ((rowsBox?.x ?? 0) + (rowsBox?.width ?? 0));
    expect(leftGutterWidth).toBeGreaterThan(0);
    expect(rightGutterWidth).toBeGreaterThan(0);
    const leftX = Math.floor(leftGutterWidth / 2);
    const rightX = paneWidth - Math.ceil(rightGutterWidth / 2);

    expect((box?.x ?? 0) + leftX).toBeLessThan(rowsBox?.x ?? 0);
    expect((box?.x ?? 0) + rightX).toBeGreaterThan(
      (rowsBox?.x ?? 0) + (rowsBox?.width ?? 0),
    );

    // Wheel from the far-left edge of the timeline pane.
    await timelineList.hover({ position: { x: leftX, y: gutterY } });
    await page.mouse.wheel(0, 600);

    await expect
      .poll(async () => timelineList.evaluate((el) => el.scrollTop), {
        timeout: 4000,
      })
      .toBeGreaterThan(startTop);

    const afterLeft = await timelineList.evaluate((el) => el.scrollTop);

    // Wheel from the far-right edge of the timeline pane. The right-edge turn
    // ticks sit over this gutter by design and forward wheel events to the
    // transcript scroller. Playwright's hover() refuses to hover through an
    // overlay, so move the real mouse to the point and confirm the ticks are
    // what the wheel lands on.
    const rightPoint = {
      x: (box?.x ?? 0) + rightX,
      y: (box?.y ?? 0) + gutterY,
    };
    await page.mouse.move(rightPoint.x, rightPoint.y);
    await expect
      .poll(() =>
        page.evaluate(
          ({ x, y }) =>
            !!document.elementFromPoint(x, y)?.closest(
              '[data-testid="turn-ticks-trigger"]',
            ),
          rightPoint,
        ),
      )
      .toBe(true);
    await page.mouse.wheel(0, 600);

    await expect
      .poll(async () => timelineList.evaluate((el) => el.scrollTop), {
        timeout: 4000,
      })
      .toBeGreaterThan(afterLeft);
  });

  test("keeps the live tail window pinned to newly appended events past the first page", async ({
    page,
    request,
  }) => {
    const sessionId = randomUUID();
    const suffix = randomUUID().slice(0, 8);
    const now = Date.now();

    const makeEvents = (count: number) =>
      Array.from({ length: count }, (_, idx) => {
        const timestamp = new Date(now + idx * 1000).toISOString();
        return {
          role: idx % 2 === 0 ? "user" : "assistant",
          content_text: `tail-anchor event ${idx + 1} ${suffix}`,
          timestamp,
          source_path: "/tmp/session.jsonl",
          source_offset: idx,
        };
      });

    await ingestSession(request, {
      id: sessionId,
      project: `tail-anchor-${suffix}`,
      started_at: new Date(now).toISOString(),
      ended_at: new Date(now + 249_000).toISOString(),
      events: makeEvents(250),
    });

    const streamConnected = page.waitForResponse(
      (response) =>
        response.url().includes(`/workspace/stream`) &&
        response.status() === 200,
    );

    await page.goto(`/timeline/${sessionId}`);
    await page.waitForSelector('body[data-ready="true"]', { timeout: 10000 });
    await streamConnected;

    const timelineList = page.getByTestId("session-timeline-list");
    await expect(timelineList).toContainText(`tail-anchor event 250 ${suffix}`);

    await ingestSession(request, {
      id: sessionId,
      project: `tail-anchor-${suffix}`,
      started_at: new Date(now).toISOString(),
      ended_at: new Date(now + 250_000).toISOString(),
      events: makeEvents(251),
    });

    await expect(timelineList).toContainText(
      `tail-anchor event 251 ${suffix}`,
      {
        timeout: 15000,
      },
    );
  });
});

test.describe("SSE Fallback", () => {
  test("workspace polling resumes after SSE stream disconnects", async ({
    page,
    context,
    request,
  }) => {
    // Shorten fallback interval so the test doesn't wait 30s
    await context.addInitScript(() => {
      (window as any).__TEST_WORKSPACE_FALLBACK_MS__ = 2_000;
      const NativeEventSource = window.EventSource;
      (window as any).__TEST_WORKSPACE_STREAMS__ = [];
      window.EventSource = class TestEventSource extends NativeEventSource {
        constructor(url: string | URL, eventSourceInitDict?: EventSourceInit) {
          super(url, eventSourceInitDict);
          (window as any).__TEST_WORKSPACE_STREAMS__.push(this);
        }
      };
    });

    const suffix = randomUUID().slice(0, 8);
    const project = `sse-fallback-${suffix}`;
    const now = Date.now();

    const sessionId = await ingestSession(request, {
      project,
      started_at: new Date(now).toISOString(),
      ended_at: null,
      events: [
        {
          role: "user",
          content_text: `initial event ${suffix}`,
          timestamp: new Date(now).toISOString(),
          source_path: "/tmp/session.jsonl",
          source_offset: 0,
        },
      ],
    });

    // Navigate and wait for SSE stream to connect
    const streamConnected = page.waitForResponse(
      (response) =>
        response.url().includes(`/workspace/stream`) &&
        response.status() === 200,
    );
    await page.goto(`/timeline/${sessionId}`);
    await page.waitForSelector('body[data-ready="true"]', { timeout: 10000 });
    await streamConnected;

    // Verify initial event is visible
    await expect(page.getByTestId("session-timeline-list")).toContainText(
      `initial event ${suffix}`,
    );

    // Close the exact connected EventSource and deliver its error callback.
    // Request routing only affects future requests and leaves an established
    // streaming response alive, which made the old test timing-dependent.
    // The page also opens the session-list and machine streams, in no fixed
    // order, so pick the live workspace stream by URL, not by creation order.
    await page.evaluate(() => {
      const streams = (window as any)
        .__TEST_WORKSPACE_STREAMS__ as EventSource[];
      const stream = streams
        .filter(
          (s) =>
            s.url.includes("/workspace/stream") &&
            s.readyState !== EventSource.CLOSED,
        )
        .at(-1);
      if (!stream) throw new Error("workspace EventSource was not captured");
      stream.close();
      stream.onerror?.(new Event("error"));
    });

    // Ingest a new event while SSE is dead
    const laterTimestamp = new Date(now + 5_000).toISOString();
    await ingestSession(request, {
      id: sessionId,
      project,
      started_at: new Date(now).toISOString(),
      ended_at: null,
      events: [
        {
          role: "user",
          content_text: `initial event ${suffix}`,
          timestamp: new Date(now).toISOString(),
          source_path: "/tmp/session.jsonl",
          source_offset: 0,
        },
        {
          role: "assistant",
          content_text: `fallback-proof event ${suffix}`,
          timestamp: laterTimestamp,
          source_path: "/tmp/session.jsonl",
          source_offset: 1,
        },
      ],
    });

    // The new event should appear via fallback polling (2s interval)
    await expect(page.getByTestId("session-timeline-list")).toContainText(
      `fallback-proof event ${suffix}`,
      { timeout: 15000 },
    );
  });
});

test.describe("Machine Filter", () => {
  test("filters API returns machines list", async ({ request }) => {
    // Ingest sessions with distinct machine names
    const machineA = `e2e-machine-a-${randomUUID().slice(0, 8)}`;
    const machineB = `e2e-machine-b-${randomUUID().slice(0, 8)}`;
    const tokenA = await enrollTestMachine(request, machineA);
    const tokenB = await enrollTestMachine(request, machineB);

    await ingestSession(request, {
      environment: machineA,
      device_id: machineA,
      agents_token: tokenA,
      project: "machine-filter-e2e",
    });
    await ingestSession(request, {
      environment: machineB,
      device_id: machineB,
      agents_token: tokenB,
      project: "machine-filter-e2e",
    });

    const resp = await request.get("/api/timeline/filters?days_back=1");
    expect(resp.ok(), `${resp.status()} ${await resp.text()}`).toBe(true);

    const data = await resp.json();
    expect(data).toHaveProperty("machines");
    expect(Array.isArray(data.machines)).toBe(true);
    expect(data.machines).toContain(machineA);
    expect(data.machines).toContain(machineB);
  });

  test("machine filter dropdown appears in filter panel", async ({
    page,
    request,
  }) => {
    const machineName = `e2e-machine-${randomUUID().slice(0, 8)}`;
    const machineToken = await enrollTestMachine(request, machineName);
    await ingestSession(request, {
      environment: machineName,
      device_id: machineName,
      agents_token: machineToken,
      project: "machine-ui-e2e",
    });

    await page.goto("/timeline");
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });
    await ensureDemoProviders(page, request);

    // Filter popover should have a machine section with the ingested machine name
    const filterPanel = page.locator("#filter-panel");
    const machineSection = filterPanel.locator(
      '[data-filter-section="machine"]',
    );
    await expect(machineSection).toBeVisible({ timeout: 8000 });
  });

  test("selecting a machine updates the URL", async ({ page, request }) => {
    const machineName = `e2e-select-${randomUUID().slice(0, 8)}`;
    const machineToken = await enrollTestMachine(request, machineName);
    await ingestSession(request, {
      environment: machineName,
      device_id: machineName,
      agents_token: machineToken,
      project: "machine-url-e2e",
    });

    await page.goto("/timeline");
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });
    await ensureDemoProviders(page, request);

    const filterPanel = page.locator("#filter-panel");

    // Wait for the machine option button to appear (filters poll from API)
    const machineBtn = filterPanel.locator(
      `[data-filter-section="machine"] [data-filter-option="${machineName}"]`,
    );
    await expect(machineBtn).toHaveCount(1, { timeout: 10000 });

    await machineBtn.click();
    await expect(page).toHaveURL(new RegExp(`device_id=${machineName}`));
  });

  test("machine filter shows only sessions from that machine", async ({
    page,
    request,
  }) => {
    const machineToken = `filter-machine-${randomUUID().slice(0, 8)}`;
    const otherToken = `other-machine-${randomUUID().slice(0, 8)}`;
    const machineAgentsToken = await enrollTestMachine(request, machineToken);
    const otherAgentsToken = await enrollTestMachine(request, otherToken);

    const keptId = await ingestSession(request, {
      environment: machineToken,
      device_id: machineToken,
      agents_token: machineAgentsToken,
      project: "machine-filter-sessions",
    });
    const otherId = await ingestSession(request, {
      environment: otherToken,
      device_id: otherToken,
      agents_token: otherAgentsToken,
      project: "machine-filter-other",
    });

    // Navigate with machine filter pre-applied
    await page.goto(`/timeline?device_id=${machineToken}`);
    await page.waitForSelector('[data-ready="true"]', { timeout: 10000 });

    // Fresh/open sessions land on the flat shelf (no repo header). Assert by
    // session id so the filter contract stays independent of inbox tiering.
    await expect(
      page.locator(`[data-testid="session-row"][data-session-id="${keptId}"]`),
    ).toBeVisible({ timeout: 10000 });
    await expect(
      page.locator(`[data-testid="session-row"][data-session-id="${otherId}"]`),
    ).toHaveCount(0);
  });
});
