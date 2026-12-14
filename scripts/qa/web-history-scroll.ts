#!/usr/bin/env bun
/**
 * Web history-scroll check: does reading back through a long session feel
 * continuous, and does coming back to a session open where the reader left?
 *
 * Drives the real SessionDetailPage in headless Chromium against a scripted
 * server (Playwright routes; projection pages read by storage-v2 cursor, each
 * answered after a fixed delay like a hosted read).
 *
 *   bun scripts/qa/web-history-scroll.ts [--only=name,name] [--out=dir] [--delay=ms]
 *
 * Scenarios:
 *   scroll_up_continuous   a reader wheels steadily up from the tail to the
 *                          session's first row, never clicking anything.
 *                          Checks: reached the first row, time spent stuck
 *                          at the top waiting for a page, largest frame-to-
 *                          frame jump of the row being read.
 *   scroll_up_folded_pages the same through pages of tool calls, which fold
 *                          into short work rows (a page adds little height).
 *   return_after_reply     the reader sends from the bottom, leaves for
 *                          another session, the reply lands, and they come
 *                          back. Checks the sent message sits at the top of
 *                          the transcript viewport, so the reply reads from
 *                          its start.
 *   return_nothing_new     the reader leaves scrolled up mid-history and
 *                          comes back with nothing new: the same row is at
 *                          the same place.
 *
 * Output: results.json and a PNG per scenario under --out (default
 * /tmp/agents/web-history-scroll/<stamp>).
 */
import { chromium } from "../playwright-store-auto.mjs";
import { mkdirSync, writeFileSync } from "node:fs";
import path from "node:path";
import type { Browser, BrowserContext, Page } from "playwright";
import { ensureFrontend } from "../ui/frontend";
import { buildRailSessionsFixture, buildSessionProseIdleFixture, makeEvent, projectionEvent } from "../ui-fixtures/sessionDetailStress";

const arg = (name: string) => process.argv.find((a) => a.startsWith(`--${name}=`))?.split("=")[1];
const only = arg("only")?.split(",").filter(Boolean);
const DELAY_MS = Number(arg("delay") ?? 350);
const stamp = new Date().toISOString().replace(/[-:]/g, "").slice(0, 15);
const outDir = arg("out") ?? path.join("/tmp/agents/web-history-scroll", stamp);
mkdirSync(outDir, { recursive: true });

const PORT = Number(process.env.WEB_STABILITY_PORT ?? 47298);
const BASE_URL = process.env.FRONTEND_URL ?? `http://127.0.0.1:${PORT}`;
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

interface Check {
  name: string;
  value: number;
  budget: number;
  unit: string;
  pass: boolean;
}
const le = (name: string, value: number, budget: number, unit: string): Check => ({
  name,
  value: Math.round(value * 10) / 10,
  budget,
  unit,
  pass: value <= budget,
});

const INIT_SCRIPT = `
(() => {
  // A production bundle reads its API base from the host's /config.js.
  if (!window.API_BASE_URL) window.API_BASE_URL = "/api";
  const NativeEventSource = window.EventSource;
  class MockEventSource {
    constructor(url) {
      this.url = String(url);
      this.readyState = 1;
      this.listeners = new Map();
      setTimeout(() => this._dispatch("connected", { session_id: "x", server_now_ms: Date.now() }), 10);
    }
    addEventListener(type, fn) {
      const set = this.listeners.get(type) || new Set();
      set.add(fn);
      this.listeners.set(type, set);
    }
    removeEventListener(type, fn) { this.listeners.get(type)?.delete(fn); }
    close() { this.readyState = 2; }
    _dispatch(type, payload) {
      const ev = new MessageEvent(type, { data: JSON.stringify(payload) });
      for (const fn of this.listeners.get(type) || []) fn(ev);
    }
  }
  window.EventSource = function (url, opts) {
    if (String(url).includes("/stream")) return new MockEventSource(url, opts);
    return new NativeEventSource(url, opts);
  };

  // Per-frame sampler: scroll position, whether the reader is parked at the
  // top waiting, and how far the row being read moved apart from scrolling.
  // The reader's own scrolling, applied synchronously so each frame knows how
  // far the rows should have moved: anything else is a jump.
  let sampling = false, frames = 0, stuckMs = 0, maxJump = 0, lastT = 0, prev = null, jumps = [], userUp = 0, longest = 0;
  const list = () => document.querySelector('[data-testid="session-timeline-list"]');
  function readRef(c) {
    const top = c.getBoundingClientRect().top;
    for (const row of c.querySelectorAll('[data-testid="session-timeline-row"][id], [data-row-kind][id]')) {
      const r = row.getBoundingClientRect();
      if (r.top >= top && r.height > 0) return { id: row.id, top: r.top };
    }
    return null;
  }
  function tick(t) {
    if (!sampling) return;
    const c = list();
    if (c) {
      const dt = lastT ? t - lastT : 0;
      lastT = t;
      if (dt > longest) longest = dt;
      frames += 1;
      if (c.scrollTop <= 2 && document.querySelector('[data-testid="session-timeline-load-older"]')) stuckMs += dt;
      if (prev) {
        const el = document.getElementById(prev.id);
        if (el) {
          const jump = el.getBoundingClientRect().top - prev.top - (userUp - prev.userUp);
          if (Math.abs(jump) > Math.abs(maxJump)) maxJump = jump;
          if (Math.abs(jump) > 2) jumps.push({ t: Math.round(t), id: prev.id, jump: Math.round(jump) });
        }
      }
      const ref = readRef(c);
      prev = ref ? { ...ref, userUp } : null;
    }
    requestAnimationFrame(tick);
  }
  window.__hist = {
    start() { sampling = true; frames = 0; stuckMs = 0; maxJump = 0; lastT = 0; prev = null; jumps = []; userUp = 0; longest = 0; requestAnimationFrame(tick); },
    scrollUp(d) {
      const c = list();
      const before = c.scrollTop;
      c.scrollTop = before - d;
      userUp += before - c.scrollTop;
      return c.scrollTop;
    },
    stop() { sampling = false; return { frames, stuckMs, maxJump, longest, jumps: jumps.slice(0, 20) }; },
  };
})();
`;

type Item = ReturnType<typeof projectionEvent>;
const OTHER_SESSION_ID = "00000000-0000-4000-8000-0000000000b2";

/** One scripted session: every row it holds, served as a tail plus older pages by cursor. */
class ScriptedSession {
  items: Item[] = [];
  revision = 1;
  constructor(
    readonly id: string,
    readonly fixture: ReturnType<typeof buildSessionProseIdleFixture>,
  ) {}
  page(limit: number, cursor: string | null) {
    const end = cursor ? this.items.findIndex((item) => item.event?.cursor === cursor) : this.items.length;
    const start = Math.max(0, end - limit);
    const items = this.items.slice(start, end);
    return {
      ...this.fixture.projection,
      items,
      total: this.items.length,
      page_offset: start,
      generation_id: "g1",
      next_cursor: start > 0 ? items[0]?.event?.cursor ?? null : null,
      has_more: start > 0,
      transcript_revision: this.revision,
    };
  }
}

let nextId = 1;
const baseTime = Date.parse("2026-04-15T08:00:00Z");
function eventItem(sessionId: string, role: string, overrides: Record<string, unknown> = {}): Item {
  const id = nextId++;
  const ts = new Date(baseTime + id * 7_000).toISOString();
  const item = projectionEvent(makeEvent(id, role, ts, overrides as never), sessionId);
  (item.event as Record<string, unknown>).cursor = `c${id}`;
  return item;
}
const PROSE = [
  "Short reply.",
  "I read the reconciler and the anchor code. The prepend path holds the reader's row by content offset, so a page arriving above does not move what is on screen.",
  "Here is the plan:\n\n1. Measure the older-page read.\n2. Prefetch before the top.\n3. Keep the reader's row still.\n\nEach step has its own check, and the harness proves the whole path frame by frame.",
];
function proseTurn(sessionId: string, n: number): Item[] {
  return [
    eventItem(sessionId, "user", { content_text: `Question ${n}: what does step ${n} change?` }),
    eventItem(sessionId, "assistant", { content_text: `Turn ${n}. ${PROSE[n % PROSE.length]}` }),
  ];
}
function toolTurn(sessionId: string, n: number, calls: number): Item[] {
  const out = [eventItem(sessionId, "user", { content_text: `Task ${n}: run the checks.` })];
  for (let i = 0; i < calls; i += 1) {
    const callId = `call-${n}-${i}`;
    out.push(eventItem(sessionId, "assistant", { tool_name: "Bash", tool_call_id: callId, tool_input_json: { command: `make check-${i}` } }));
    out.push(eventItem(sessionId, "tool", { tool_name: "Bash", tool_call_id: callId, tool_output_text: `ok ${i}` }));
  }
  out.push(eventItem(sessionId, "assistant", { content_text: `Task ${n} done.` }));
  return out;
}

class Harness {
  context!: BrowserContext;
  page!: Page;
  sessions = new Map<string, ScriptedSession>();
  olderReads: number[] = [];

  add(session: ScriptedSession) {
    this.sessions.set(session.id, session);
  }

  async open(browser: Browser, sessionId: string): Promise<void> {
    this.context = await browser.newContext({ viewport: { width: 1440, height: 900 }, reducedMotion: "reduce" });
    await this.context.addInitScript(INIT_SCRIPT);
    await this.context.route(`${BASE_URL}/api/**`, async (route) => {
      const url = new URL(route.request().url());
      const pathname = url.pathname;
      const json = (body: unknown) => route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(body) });
      const m = pathname.match(/^\/api\/timeline\/sessions\/([^/]+)(\/[a-z-]+)?$/);
      const s = m ? this.sessions.get(m[1]) : undefined;
      if (s) {
        const sub = m![2] ?? "";
        const session = { ...s.fixture.session, id: s.id };
        if (sub === "") return json(session);
        if (sub === "/thread") return json({ ...s.fixture.thread, root_session_id: s.id, head_session_id: s.id, sessions: [session] });
        if (sub === "/workspace") {
          return json({ ...s.fixture.workspace, session, thread: { ...s.fixture.thread, root_session_id: s.id, head_session_id: s.id, sessions: [session] }, projection: s.page(200, null), transcript_revision: s.revision });
        }
        if (sub === "/projection") {
          const cursor = url.searchParams.get("cursor");
          const anchor = url.searchParams.get("anchor");
          const limit = Number(url.searchParams.get("limit") ?? 200);
          if (anchor === "tail" && cursor) {
            const t0 = Date.now();
            await sleep(DELAY_MS);
            this.olderReads.push(Date.now() - t0);
          }
          if (anchor !== "tail" && cursor) {
            // A delta read newer than the cursor.
            const from = s.items.findIndex((item) => item.event?.cursor === cursor);
            const items = from >= 0 ? s.items.slice(from + 1) : s.items;
            return json({ ...s.page(200, null), items, has_more: false });
          }
          return json(s.page(limit, anchor === "tail" ? cursor : null));
        }
        if (sub === "/turns") return json({ total: 0, turns: [] });
        if (sub === "/subagents") return json({ subagents: [] });
        if (sub === "/turn-index") return json({ turns: [] });
        return json({});
      }
      if (pathname === "/api/timeline/sessions") {
        const first = [...this.sessions.values()][0];
        return json(buildRailSessionsFixture({ ...first.fixture.session, id: first.id }));
      }
      if (/^\/api\/sessions\/[^/]+\/lock$/.test(pathname)) return json({ locked: false });
      if (/^\/api\/sessions\/[^/]+\/inputs$/.test(pathname)) return json([]);
      if (pathname === "/api/auth/status") return json({ authenticated: true, user: { id: 1, email: "qa@longhouse.ai", display_name: "QA", role: "admin" } });
      if (pathname === "/api/auth/methods") return json({ google: false, password: false, sso: false, sso_url: null });
      if (pathname === "/api/auth/me") return json({ id: 1, email: "qa@longhouse.ai", name: "QA", role: "admin" });
      return json({});
    });
    this.page = await this.context.newPage();
    this.page.on("pageerror", (err) => console.error("[pageerror]", err.message));
    await this.page.goto(`${BASE_URL}/timeline/${sessionId}`, { waitUntil: "domcontentloaded" });
    await this.page.locator('[data-testid="session-timeline-row"]').first().waitFor({ state: "visible", timeout: 15_000 });
    await sleep(800);
  }

  async navigate(sessionId: string): Promise<void> {
    await this.page.evaluate((id) => {
      history.pushState({}, "", `/timeline/${id}`);
      dispatchEvent(new PopStateEvent("popstate"));
    }, sessionId);
    await sleep(600);
  }

  async back(): Promise<void> {
    await this.page.evaluate(() => history.back());
  }

  geometry() {
    return this.page.evaluate(() => {
      const c = document.querySelector('[data-testid="session-timeline-list"]') as HTMLElement;
      return { scrollTop: c.scrollTop, scrollHeight: c.scrollHeight, clientHeight: c.clientHeight, top: c.getBoundingClientRect().top };
    });
  }

  rowTop(id: number) {
    return this.page.evaluate((rowId) => {
      const c = document.querySelector('[data-testid="session-timeline-list"]') as HTMLElement;
      const el = document.getElementById(rowId);
      return el ? el.getBoundingClientRect().top - c.getBoundingClientRect().top : null;
    }, `event-${id}`);
  }

  async shot(name: string) {
    await this.page.screenshot({ path: path.join(outDir, `${name}.png`) });
  }

  async close() {
    await this.context?.close();
  }
}

/** Wheel up at a steady reading pace until the first row shows or time runs out. */
async function wheelToFirstRow(h: Harness, firstId: number, budgetMs: number) {
  await h.page.evaluate(() => (window as unknown as { __hist: { start(): void } }).__hist.start());
  const t0 = Date.now();
  let reached = false;
  while (Date.now() - t0 < budgetMs) {
    const scrollTop = await h.page.evaluate(() => (window as unknown as { __hist: { scrollUp(d: number): number } }).__hist.scrollUp(240));
    await sleep(40);
    if (scrollTop <= 2 && (await h.rowTop(firstId)) !== null) {
      reached = true;
      break;
    }
  }
  const elapsed = Date.now() - t0;
  const stats = (await h.page.evaluate(() => (window as unknown as { __hist: { stop(): unknown } }).__hist.stop())) as {
    frames: number;
    stuckMs: number;
    maxJump: number;
    longest: number;
    jumps: unknown[];
  };
  return { reached, elapsed, ...stats };
}

interface Scenario {
  name: string;
  run(browser: Browser): Promise<{ checks: Check[]; notes: Record<string, unknown> }>;
}

function longSession(id: string, build: (sid: string, n: number) => Item[], turns: number) {
  const s = new ScriptedSession(id, buildSessionProseIdleFixture());
  for (let n = 0; n < turns; n += 1) s.items.push(...build(id, n));
  return s;
}

const scenarios: Scenario[] = [
  {
    name: "scroll_up_continuous",
    async run(browser) {
      const h = new Harness();
      nextId = 1;
      const s = longSession("00000000-0000-4000-8000-0000000000a1", proseTurn, 500);
      h.add(s);
      try {
        await h.open(browser, s.id);
        const firstId = Number(s.items[0].event!.id);
        const cdp = process.env.HIST_PROFILE ? await h.context.newCDPSession(h.page) : null;
        if (cdp) {
          await cdp.send("Profiler.enable");
          await cdp.send("Profiler.setSamplingInterval", { interval: 200 });
          await cdp.send("Profiler.start");
        }
        const r = await wheelToFirstRow(h, firstId, 60_000);
        if (cdp) {
          const { profile } = (await cdp.send("Profiler.stop")) as { profile: unknown };
          writeFileSync(path.join(outDir, "scroll_up_continuous.cpuprofile"), JSON.stringify(profile));
        }
        await h.shot("scroll_up_continuous");
        return {
          checks: [
            le("reached first row (0=yes)", r.reached ? 0 : 1, 0, "bool"),
            le("stuck at top waiting", r.stuckMs, 150, "ms"),
            le("max row jump", Math.abs(r.maxJump), 2, "px"),
          ],
          notes: { elapsedMs: r.elapsed, frames: r.frames, longestFrameMs: Math.round(r.longest), olderReads: h.olderReads.length, rows: s.items.length, jumps: r.jumps },
        };
      } finally {
        await h.close();
      }
    },
  },
  {
    name: "scroll_up_folded_pages",
    async run(browser) {
      const h = new Harness();
      nextId = 1;
      const s = longSession("00000000-0000-4000-8000-0000000000a1", (sid, n) => toolTurn(sid, n, 30), 20);
      h.add(s);
      try {
        await h.open(browser, s.id);
        const firstId = Number(s.items[0].event!.id);
        const r = await wheelToFirstRow(h, firstId, 60_000);
        await h.shot("scroll_up_folded_pages");
        return {
          checks: [
            le("reached first row (0=yes)", r.reached ? 0 : 1, 0, "bool"),
            le("stuck at top waiting", r.stuckMs, 150, "ms"),
            le("max row jump", Math.abs(r.maxJump), 2, "px"),
          ],
          notes: { elapsedMs: r.elapsed, frames: r.frames, longestFrameMs: Math.round(r.longest), olderReads: h.olderReads.length, rows: s.items.length, jumps: r.jumps },
        };
      } finally {
        await h.close();
      }
    },
  },
  {
    name: "return_after_reply",
    async run(browser) {
      const h = new Harness();
      nextId = 1;
      const a = longSession("00000000-0000-4000-8000-0000000000a1", proseTurn, 60);
      const b = longSession(OTHER_SESSION_ID, proseTurn, 4);
      h.add(a);
      h.add(b);
      try {
        await h.open(browser, a.id);
        // The reader's message lands while they watch at the bottom.
        const sent = eventItem(a.id, "user", { content_text: "Please make history scrolling seamless. SENT_TOKEN" });
        a.items.push(sent);
        a.revision += 1;
        await h.page.evaluate(() => window.dispatchEvent(new Event("focus")));
        await sleep(1500);
        await h.navigate(b.id);
        // The reply lands while they are away: work, then a long answer.
        a.items.push(...toolTurn(a.id, 999, 6).slice(1, -1));
        a.items.push(eventItem(a.id, "assistant", { content_text: Array.from({ length: 40 }, (_, i) => `Reply paragraph ${i + 1}. The prefetch and the anchor now cooperate so nothing jumps.`).join("\n\n") }));
        a.revision += 1;
        await h.back();
        await sleep(2500);
        const top = await h.rowTop(Number(sent.event!.id));
        const g = await h.geometry();
        await h.shot("return_after_reply");
        // The sent message should sit at the top of the transcript viewport.
        const offset = top === null ? 9999 : Math.abs(top - 0);
        return {
          checks: [le("sent message offset from top", offset, 48, "px")],
          notes: { top, ...g, atBottom: g.scrollHeight - g.scrollTop - g.clientHeight < 24 },
        };
      } finally {
        await h.close();
      }
    },
  },
  {
    name: "return_nothing_new",
    async run(browser) {
      const h = new Harness();
      nextId = 1;
      const a = longSession("00000000-0000-4000-8000-0000000000a1", proseTurn, 60);
      const b = longSession(OTHER_SESSION_ID, proseTurn, 4);
      h.add(a);
      h.add(b);
      try {
        await h.open(browser, a.id);
        const g = await h.geometry();
        await h.page.mouse.move(700, g.top + g.clientHeight / 2);
        for (let i = 0; i < 10; i += 1) {
          await h.page.mouse.wheel(0, -300);
          await sleep(30);
        }
        await sleep(400);
        const before = await h.page.evaluate(() => {
          const c = document.querySelector('[data-testid="session-timeline-list"]') as HTMLElement;
          const top = c.getBoundingClientRect().top;
          for (const row of c.querySelectorAll('[data-testid="session-timeline-row"][id]')) {
            const r = row.getBoundingClientRect();
            if (r.top >= top) return { id: row.id, top: r.top - top };
          }
          return null;
        });
        await h.navigate(b.id);
        await h.back();
        await sleep(2000);
        const after = before
          ? await h.page.evaluate((id) => {
              const c = document.querySelector('[data-testid="session-timeline-list"]') as HTMLElement;
              const el = document.getElementById(id);
              return el ? el.getBoundingClientRect().top - c.getBoundingClientRect().top : null;
            }, before.id)
          : null;
        await h.shot("return_nothing_new");
        const drift = before && after !== null ? Math.abs(after - before.top) : 9999;
        return { checks: [le("reading row drift", drift, 4, "px")], notes: { before, after } };
      } finally {
        await h.close();
      }
    },
  },
];

const stopFrontend = await ensureFrontend(BASE_URL, { handleSignals: false, bundled: true });
const executablePath = process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH || undefined;
const browser = await chromium.launch({ ...(executablePath ? { executablePath } : {}), args: ["--enable-unsafe-swiftshader"] });
const results: Array<{ name: string; checks: Check[]; notes?: Record<string, unknown>; error?: string }> = [];
try {
  for (const scenario of scenarios) {
    if (only && !only.includes(scenario.name)) continue;
    try {
      const { checks, notes } = await scenario.run(browser);
      results.push({ name: scenario.name, checks, notes });
    } catch (error) {
      results.push({ name: scenario.name, checks: [], error: String((error as Error).stack ?? error) });
    }
  }
} finally {
  await browser.close();
  await stopFrontend();
}

let failed = 0;
for (const r of results) {
  if (r.error) {
    failed += 1;
    console.log(`ERROR ${r.name}\n  ${r.error.split("\n").slice(0, 4).join("\n  ")}`);
    continue;
  }
  for (const c of r.checks) {
    if (!c.pass) failed += 1;
    console.log(`${c.pass ? "ok  " : "FAIL"} ${r.name.padEnd(24)} ${c.name.padEnd(30)} ${String(c.value).padStart(8)} ${c.unit.padEnd(5)} (budget <= ${c.budget})`);
  }
  console.log(`     ${r.name.padEnd(24)} ${JSON.stringify(r.notes ?? {}).slice(0, 300)}`);
}
writeFileSync(path.join(outDir, "results.json"), JSON.stringify({ results, failed }, null, 2));
console.log(`Results saved to ${path.join(outDir, "results.json")}`);
process.exit(failed > 0 ? 1 : 0);
