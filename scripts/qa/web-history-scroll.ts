#!/usr/bin/env bun
/**
 * Web history-scroll check: does reading back through a long session feel
 * continuous, and does coming back to a session open where the reader left?
 *
 * Drives the real SessionDetailPage in headless Chromium (or WebKit) against
 * a scripted server (Playwright routes; transcript windows opened farther back by
 * cursor, each answered after a fixed delay like a hosted read; images load
 * after the same delay, and every second one fails at once).
 *
 *   bun scripts/qa/web-history-scroll.ts [--only=name,name] [--skip=name,name] [--out=dir] [--delay=ms]
 *       [--browser=chromium|webkit] [--real=dir]
 *
 * Inertia: the row under the reader's eye (a third of the way down the
 * viewport) never moves on screen unless the reader moved it. Every scenario
 * measures that row each painted frame, minus the reader's own scrolling, and
 * fails above 2 px.
 *
 * Scenarios:
 *   scroll_up_continuous   a reader wheels steadily up from the tail to the
 *                          session's first row, never clicking anything.
 *                          Checks: reached the first row, time spent stuck
 *                          at the top waiting for a page, largest frame-to-
 *                          frame jump of the row being read.
 *   scroll_up_folded_pages the same through pages of tool calls, which fold
 *                          into short work rows (a page adds little height).
 *   scroll_up_images       the same past pasted screenshots that load, or
 *                          fail, as their rows come into view.
 *   return_after_reply     the reader sends from the bottom, leaves for
 *                          another session, the reply lands, and they come
 *                          back. Checks the sent message sits at the top of
 *                          the transcript viewport, so the reply reads from
 *                          its start.
 *   return_nothing_new     the reader leaves scrolled up mid-history and
 *                          comes back with nothing new: the same row is at
 *                          the same place.
 *   return_after_sending_elsewhere
 *                          the reader leaves scrolled up mid-history, sends
 *                          more messages from another device, and comes back:
 *                          they land on the last message they sent, not on
 *                          the old row.
 *   return_long_turn       the reader leaves at the bottom of a long running
 *                          turn; a tool call folded into the already-read
 *                          update plus a long closing reply land while away.
 *                          They come back at the start of the new reply, not
 *                          the already-read update or the bottom.
 *   return_cold_unread     a fresh tab opens an unread finished session with
 *                          commentary, tools and a tall final_answer: lands
 *                          at the top of the final_answer, not the bottom.
 *
 * With --real=dir, each captured session there (scripts/qa/capture-timeline-
 * pages.py; real transcript text, so never in the repo) adds three more:
 *   real_scroll_up_<id>        wheel to the start of the capture.
 *   real_parked_prefetch_<id>  scroll until an older page is in flight, stop,
 *                              and read while it lands above, four times.
 *   real_parked_live_<id>      two screens up from the tail while new rows
 *                              arrive below.
 *
 * Output: results.json and a PNG per scenario under --out (default
 * /tmp/agents/web-history-scroll/<stamp>).
 */
import { chromium } from "../playwright-store-auto.mjs";
import { mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import type { Browser, BrowserContext, Page } from "playwright";
import { ensureFrontend, selectScenarios } from "../ui/frontend";
import { buildRailSessionsFixture, buildSessionProseIdleFixture, makeEvent, projectionEvent } from "../ui-fixtures/sessionDetailStress";
import { answerTranscript } from "../ui-fixtures/transcriptServer";

const arg = (name: string) => process.argv.find((a) => a.startsWith(`--${name}=`))?.split("=")[1];
const only = arg("only")?.split(",").filter(Boolean);
const skip = arg("skip")?.split(",").filter(Boolean) ?? [];
const DELAY_MS = Number(arg("delay") ?? 350);
const BROWSER = arg("browser") ?? "chromium";
// Captured real sessions (scripts/qa/capture-timeline-pages.py writes them;
// they hold real transcript text, so they live outside the repo).
const REAL_DIR = arg("real");
const stamp = new Date().toISOString().replace(/[-:]/g, "").slice(0, 15);
const outDir = arg("out") ?? path.join("/tmp/agents/web-history-scroll", stamp);
mkdirSync(outDir, { recursive: true });

const PORT = Number(process.env.WEB_STABILITY_PORT ?? 47298);
const BASE_URL = process.env.FRONTEND_URL ?? `http://127.0.0.1:${PORT}`;
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
const IMAGE_16x9 = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAABAAAAAJCAIAAAC0SDtlAAAAE0lEQVR4nGOIcjMiCTGMahgUGgDctHYhhkWePAAAAABJRU5ErkJggg==", "base64");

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
  // top waiting, and how far the row under the reader's eye moved apart from
  // their own scrolling. The eye line sits a third of the way down the
  // viewport; the row there is the innermost row crossing it. The reader's own
  // scrolling is applied synchronously so each frame knows how far rows should
  // have moved: anything else is drift.
  let sampling = false, frames = 0, stuckMs = 0, maxJump = 0, lastT = 0, prev = null, jumps = [], userUp = 0, longest = 0, lost = 0;
  const ROWS = '[data-testid="session-timeline-row"][id], [data-row-kind][id]';
  const list = () => document.querySelector('[data-testid="session-timeline-list"]');
  function readRef(c) {
    const box = c.getBoundingClientRect();
    const eye = box.top + c.clientHeight / 3;
    let best = null;
    for (const row of c.querySelectorAll(ROWS)) {
      const r = row.getBoundingClientRect();
      if (r.height > 0 && r.top <= eye && r.bottom > eye) best = { id: row.id, top: r.top };
    }
    return best;
  }
  // Measure what is painted. requestAnimationFrame runs before layout and
  // before ResizeObserver callbacks, which is where the page corrects a row
  // that changed height, so a rAF read can see a frame the reader never does.
  // Observers are notified in the order they were created: a probe observer
  // made after the page's own (at start) runs after its corrections, right
  // before paint. Each frame nudges the probe so it fires every frame.
  let probe = null, probeRO = null, pendingT = 0, flip = false;
  function tick(t) {
    if (!sampling) return;
    pendingT = t;
    flip = !flip;
    if (probe) probe.style.width = flip ? "2px" : "1px";
    requestAnimationFrame(tick);
  }
  function measure(t) {
    if (!sampling) return;
    const c = list();
    if (c) {
      const dt = lastT ? t - lastT : 0;
      lastT = t;
      if (dt > longest) longest = dt;
      frames += 1;
      if (c.scrollTop <= 2 && document.querySelector('[data-testid="session-timeline-load-older"] [role="status"], [data-testid="session-timeline-load-older"] button')) stuckMs += dt;
      if (prev) {
        const el = document.getElementById(prev.id);
        if (el && el.getBoundingClientRect().height > 0) {
          const jump = el.getBoundingClientRect().top - prev.top - (userUp - prev.userUp);
          if (Math.abs(jump) > Math.abs(maxJump)) maxJump = jump;
          if (Math.abs(jump) > 2) jumps.push({ t: Math.round(t), id: prev.id, jump: Math.round(jump), st: Math.round(c.scrollTop), prevSt: prev.st, sh: c.scrollHeight, prevSh: prev.sh, userDelta: userUp - prev.userUp });
        } else {
          lost += 1;
        }
      }
      const ref = readRef(c);
      prev = ref ? { ...ref, userUp, st: Math.round(c.scrollTop), sh: c.scrollHeight } : null;
    }
  }

  window.__hist = {
    start() {
      sampling = true; frames = 0; stuckMs = 0; maxJump = 0; lastT = 0; prev = null; jumps = []; userUp = 0; longest = 0; lost = 0;
      if (!probe) {
        probe = document.createElement("div");
        probe.style.cssText = "position:fixed;left:0;top:0;width:1px;height:1px;pointer-events:none;opacity:0";
        document.body.appendChild(probe);
      }
      probeRO?.disconnect();
      probeRO = new ResizeObserver(() => measure(pendingT));
      probeRO.observe(probe);
      requestAnimationFrame(tick);
    },
    scrollUp(d) {
      const c = list();
      const before = c.scrollTop;
      c.scrollTop = before - d;
      userUp += before - c.scrollTop;
      return c.scrollTop;
    },
    stop() { sampling = false; probeRO?.disconnect(); return { frames, stuckMs, maxJump, longest, lost, jumps: jumps.slice(0, 20) }; },
  };
})();
`;

type Item = ReturnType<typeof projectionEvent>;
const OTHER_SESSION_ID = "00000000-0000-4000-8000-0000000000b2";

/** One scripted session: every row it holds, opened at its tail and farther back as the reader asks. */
class ScriptedSession {
  items: Item[] = [];
  revision = 1;
  constructor(
    readonly id: string,
    readonly fixture: ReturnType<typeof buildSessionProseIdleFixture>,
  ) {}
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

/** A turn whose message carries a pasted screenshot; on every other turn its link has expired. */
function imageTurn(sessionId: string, n: number): Item[] {
  const urls = [`/api/sessions/${sessionId}/input-attachments/shot-${n}${n % 2 === 1 ? "-fail" : ""}`];
  return [
    eventItem(sessionId, "user", {
      content_text: `Turn ${n}: here is what I see on screen.`,
      input_origin: {
        authored_via: "longhouse",
        origin: "user",
        attachments: urls.map((url, i) => ({ filename: `shot-${i}.png`, mime_type: "image/png", byte_size: 120_000, url })),
        attachment_count: urls.length,
        attachment_urls: urls,
      },
    }),
    eventItem(sessionId, "assistant", { content_text: `Turn ${n}. ${PROSE[n % PROSE.length]}` }),
  ];
}

class Harness {
  context!: BrowserContext;
  page!: Page;
  sessions = new Map<string, ScriptedSession>();
  olderReads: number[] = [];
  olderStarts = 0;
  imageReads = 0;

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
      if (route.request().resourceType() === "image") {
        // Attachments and media load a moment after their row draws, like a
        // hosted read: a 16:9 picture, the shape of a screenshot. Every
        // second one fails at once (and any URL that asks to), as an expired
        // link does: a row must not change height either way.
        this.imageReads += 1;
        if (pathname.includes("-fail") || (!pathname.includes("/shot-") && this.imageReads % 2 === 0)) return route.fulfill({ status: 404, body: "" });
        await sleep(DELAY_MS);
        return route.fulfill({ status: 200, contentType: "image/png", body: IMAGE_16x9 });
      }
      const m = pathname.match(/^\/api\/timeline\/sessions\/([^/]+)(\/[a-z-]+)?$/);
      const s = m ? this.sessions.get(m[1]) : undefined;
      if (s) {
        const sub = m![2] ?? "";
        const session = { ...s.fixture.session, id: s.id };
        if (sub === "") return json(session);
        if (sub === "/thread") return json({ ...s.fixture.thread, root_session_id: s.id, head_session_id: s.id, sessions: [session] });
        if (sub === "/workspace") {
          return json({ ...s.fixture.workspace, session, thread: { ...s.fixture.thread, root_session_id: s.id, head_session_id: s.id, sessions: [session] }, transcript_revision: s.revision });
        }
        if (sub === "/transcript") {
          const ask = route.request().postDataJSON();
          const answer = answerTranscript({ session_id: s.id, items: s.items, transcript_revision: s.revision }, ask);
          if (ask.extend) {
            this.olderStarts += 1;
            const t0 = Date.now();
            await sleep(DELAY_MS);
            this.olderReads.push(Date.now() - t0);
          }
          return json(answer);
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
/** For a page that never gets there. A scroll takes 30 s on an idle host and over 60 s beside two CI runs. */
const SCROLL_LIMIT_MS = 180_000;

async function wheelToFirstRow(h: Harness, firstId: number, budgetMs: number) {
  await h.page.evaluate(() => (window as unknown as { __hist: { start(): void } }).__hist.start());
  const t0 = Date.now();
  let reached = false;
  while (Date.now() - t0 < budgetMs) {
    const scrollTop = await h.page.evaluate(() => (window as unknown as { __hist: { scrollUp(d: number): number } }).__hist.scrollUp(240));
    await sleep(40);
    if (scrollTop <= 2 && (firstId < 0 ? (await h.page.locator('[data-testid="session-timeline-load-older"]').count()) === 0 : (await h.rowTop(firstId)) !== null)) {
      reached = true;
      break;
    }
  }
  const elapsed = Date.now() - t0;
  const stats = (await h.page.evaluate(() => (window as unknown as { __hist: { stop(): unknown } }).__hist.stop())) as Stats;
  return { reached, elapsed, ...stats };
}

type Hist = { __hist: { start(): void; stop(): unknown; scrollUp(d: number): number } };
type Stats = { frames: number; stuckMs: number; maxJump: number; longest: number; lost: number; jumps: unknown[] };

/** Samples drift of the row under the reader's eye while the reader does nothing. */
async function parked(h: Harness, ms: number, during?: () => Promise<void>): Promise<Stats> {
  await h.page.evaluate(() => (window as unknown as Hist).__hist.start());
  await during?.();
  await sleep(ms);
  return (await h.page.evaluate(() => (window as unknown as Hist).__hist.stop())) as Stats;
}

/** Scrolls up in reading-size steps until an older page is in flight, then stops. */
async function scrollUntilPrefetch(h: Harness, budgetMs: number): Promise<boolean> {
  const reads = h.olderStarts;
  const t0 = Date.now();
  while (Date.now() - t0 < budgetMs) {
    await h.page.evaluate(() => (window as unknown as Hist).__hist.scrollUp(240));
    await sleep(60);
    if (h.olderStarts > reads) return true;
  }
  return false;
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
        const r = await wheelToFirstRow(h, firstId, SCROLL_LIMIT_MS);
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
        const r = await wheelToFirstRow(h, firstId, SCROLL_LIMIT_MS);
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
    name: "scroll_up_images",
    async run(browser) {
      // Pasted screenshots load (or fail) a moment after their rows draw,
      // while the reader scrolls up past them.
      const h = new Harness();
      nextId = 1;
      const s = longSession("00000000-0000-4000-8000-0000000000a1", imageTurn, 300);
      h.add(s);
      try {
        await h.open(browser, s.id);
        const firstId = Number(s.items[0].event!.id);
        const r = await wheelToFirstRow(h, firstId, SCROLL_LIMIT_MS);
        await h.shot("scroll_up_images");
        return {
          checks: [le("reached first row (0=yes)", r.reached ? 0 : 1, 0, "bool"), le("max eye-row drift", Math.abs(r.maxJump), 2, "px")],
          notes: { elapsedMs: r.elapsed, frames: r.frames, imageReads: h.imageReads, olderReads: h.olderStarts, rows: s.items.length, jumps: r.jumps },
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
  {
    name: "return_after_sending_elsewhere",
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
        await h.navigate(b.id);
        for (let n = 100; n < 106; n += 1) a.items.push(...proseTurn(a.id, n));
        const sent = eventItem(a.id, "user", { content_text: "Sent from the phone. SENT_TOKEN" });
        a.items.push(sent, eventItem(a.id, "assistant", { content_text: Array.from({ length: 40 }, (_, i) => `Reply paragraph ${i + 1}.`).join("\n\n") }));
        a.revision += 1;
        await h.back();
        await sleep(2500);
        const top = await h.rowTop(Number(sent.event!.id));
        await h.shot("return_after_sending_elsewhere");
        return {
          checks: [le("last sent message offset from top", top === null ? 9999 : Math.abs(top), 48, "px")],
          notes: { top, ...(await h.geometry()) },
        };
      } finally {
        await h.close();
      }
    },
  },
  {
    name: "return_long_turn",
    async run(browser) {
      const h = new Harness();
      nextId = 1;
      const a = longSession("00000000-0000-4000-8000-0000000000a1", proseTurn, 20);
      const b = longSession(OTHER_SESSION_ID, proseTurn, 4);
      const longProse = Array.from(
        { length: 12 },
        (_, i) => `Paragraph ${i + 1}. The runtime migration moves tenant state into an explicit struct and removes the global cache.`,
      ).join("\n\n");
      const turnStart = eventItem(a.id, "user", { content_text: `Migrate the runtime.\n\n${longProse}` });
      a.items.push(turnStart);
      for (let step = 0; step < 10; step += 1) {
        a.items.push(eventItem(a.id, "assistant", { content_text: `Update ${step}.\n\n${longProse}` }));
        const callId = `long-call-${step}`;
        a.items.push(eventItem(a.id, "assistant", { tool_name: "Bash", tool_call_id: callId, tool_input_json: { command: `cargo test --step ${step}` } }));
        a.items.push(eventItem(a.id, "tool", { tool_name: "Bash", tool_call_id: callId, tool_output_text: `ok ${step}` }));
      }
      const lastMessage = eventItem(a.id, "assistant", { content_text: `Still running; checking the next crate.\n\n${longProse}` });
      a.items.push(lastMessage);
      h.add(a);
      h.add(b);
      try {
        await h.open(browser, a.id);
        await h.navigate(b.id);
        // Work lands after the last update while they are away, folded into a
        // work row keyed by that update.
        const callId = "long-call-away";
        a.items.push(eventItem(a.id, "assistant", { tool_name: "Bash", tool_call_id: callId, tool_input_json: { command: "cargo test --away" } }));
        a.items.push(eventItem(a.id, "tool", { tool_name: "Bash", tool_call_id: callId, tool_output_text: "ok away" }));
        const finalReply = eventItem(a.id, "assistant", { content_text: `The away check passed.\n\n${longProse}\n\n${longProse}` });
        a.items.push(finalReply);
        a.revision += 1;
        await h.back();
        await sleep(2500);
        const answerTop = await h.rowTop(Number(finalReply.event!.id));
        const turnTop = await h.rowTop(Number(turnStart.event!.id));
        await h.shot("return_long_turn");
        const answerOffset = answerTop === null ? 9999 : Math.abs(answerTop - 12);
        return {
          checks: [
            le("unread reply offset from top", answerOffset, 24, "px"),
            le("turn start above the viewport", turnTop === null ? 0 : turnTop, -1000, "px"),
          ],
          notes: { answerTop, turnTop, answerEventId: finalReply.event!.id },
        };
      } finally {
        await h.close();
      }
    },
  },
  {
    name: "return_cold_unread",
    async run(browser) {
      const h = new Harness();
      nextId = 1;
      const a = longSession("00000000-0000-4000-8000-0000000000a1", proseTurn, 6);
      const longProse = Array.from(
        { length: 16 },
        (_, i) => `Paragraph ${i + 1}. The runtime now keeps unread replies readable from the top on cold open.`,
      ).join("\n\n");
      a.items.push(eventItem(a.id, "user", { content_text: "Summarize the full migration plan." }));
      a.items.push(eventItem(a.id, "assistant", { content_text: `Checking modules first.\n\n${longProse}`, message_phase: "commentary" }));
      a.items.push(...toolTurn(a.id, 777, 4).slice(1, -1));
      const finalReply = eventItem(a.id, "assistant", {
        content_text: `COLD_FINAL_ANSWER_TOKEN\n\n${longProse}\n\n${longProse}`,
        message_phase: "final_answer",
      });
      a.items.push(finalReply);
      const state = (a.fixture.session as { session_state: Record<string, unknown> }).session_state;
      state.unread = true;
      state.activity = { state: "quiescent", raw_kind: null, tool: null, observed_at: "2026-04-15T15:40:00Z", valid_until: null };
      state.turn = { started_at: "2026-04-15T15:24:00Z", active_call_count: 0, lead_call: null };
      h.add(a);
      try {
        await h.open(browser, a.id);
        await sleep(1000);
        const answerTop = await h.rowTop(Number(finalReply.event!.id));
        const g = await h.geometry();
        await h.shot("return_cold_unread");
        const answerOffset = answerTop === null ? 9999 : Math.abs(answerTop - 12);
        return {
          checks: [le("cold unread final_answer offset from top", answerOffset, 24, "px")],
          notes: { answerTop, ...g, atBottom: g.scrollHeight - g.scrollTop - g.clientHeight < 24 },
        };
      } finally {
        await h.close();
      }
    },
  },
];

/** A captured real session served the same way. */
function realSession(file: string): ScriptedSession {
  const cap = JSON.parse(readFileSync(file, "utf8")) as {
    workspace: { session: { id: string }; thread: unknown; projection: Record<string, unknown> } & Record<string, unknown>;
    items: Item[];
  };
  const ws = cap.workspace;
  const fixture = { session: ws.session, thread: ws.thread, workspace: ws, projection: ws.projection } as unknown as ReturnType<typeof buildSessionProseIdleFixture>;
  const s = new ScriptedSession(ws.session.id, fixture);
  s.items = cap.items;
  return s;
}

const driftChecks = (r: Stats) => [le("max eye-row drift", Math.abs(r.maxJump), 2, "px")];
const driftNotes = (h: Harness, r: Stats, extra: Record<string, unknown> = {}) => ({
  frames: r.frames,
  lostAnchorFrames: r.lost,
  olderReads: h.olderStarts,
  longestFrameMs: Math.round(r.longest),
  jumps: r.jumps,
  ...extra,
});

if (REAL_DIR) {
  for (const file of readdirSync(REAL_DIR).filter((f) => f.endsWith(".json") && /^[0-9a-f-]{36}\.json$/.test(f))) {
    const full = path.join(REAL_DIR, file);
    const tag = file.slice(0, 8);
    scenarios.push({
      name: `real_scroll_up_${tag}`,
      async run(browser) {
        const h = new Harness();
        const s = realSession(full);
        h.add(s);
        try {
          await h.open(browser, s.id);
          const r = await wheelToFirstRow(h, -1, 30_000);
          await h.shot(`real_scroll_up_${tag}`);
          return {
            checks: [le("stuck at top waiting", r.stuckMs, 150, "ms"), ...driftChecks(r)],
            notes: driftNotes(h, r, { rows: s.items.length, elapsedMs: r.elapsed }),
          };
        } finally {
          await h.close();
        }
      },
    });
    scenarios.push({
      name: `real_parked_prefetch_${tag}`,
      async run(browser) {
        // The reader scrolls up until an older page is in flight, then stops
        // and reads while it lands above them. Four times.
        const h = new Harness();
        const s = realSession(full);
        h.add(s);
        let worst: Stats | null = null;
        const all: Stats[] = [];
        try {
          await h.open(browser, s.id);
          for (let i = 0; i < 4; i += 1) {
            if (!(await scrollUntilPrefetch(h, 20_000))) break;
            const r = await parked(h, DELAY_MS + 1200);
            all.push(r);
            if (!worst || Math.abs(r.maxJump) > Math.abs(worst.maxJump)) worst = r;
          }
          await h.shot(`real_parked_prefetch_${tag}`);
          const w = worst ?? { frames: 0, stuckMs: 0, maxJump: 0, longest: 0, lost: 0, jumps: [] };
          return {
            checks: [le("older page landed (0=yes)", all.length > 0 ? 0 : 1, 0, "bool"), ...driftChecks(w)],
            notes: driftNotes(h, w, { perPage: all.map((r) => Math.round(r.maxJump * 10) / 10) }),
          };
        } finally {
          await h.close();
        }
      },
    });
    scenarios.push({
      name: `real_parked_live_${tag}`,
      async run(browser) {
        // The reader is two screens up from the tail when the session moves
        // on: rows append below them and the running work settles.
        const h = new Harness();
        const s = realSession(full);
        const tail = s.items.splice(s.items.length - 40, 40);
        h.add(s);
        try {
          await h.open(browser, s.id);
          for (let i = 0; i < 8; i += 1) await h.page.evaluate(() => (window as unknown as Hist).__hist.scrollUp(240));
          await sleep(500);
          const r = await parked(h, 2500, async () => {
            for (let i = 0; i < 4; i += 1) {
              s.items.push(...tail.splice(0, 10));
              s.revision += 1;
              await h.page.evaluate(() => window.dispatchEvent(new Event("focus")));
              await sleep(500);
            }
          });
          await h.shot(`real_parked_live_${tag}`);
          return { checks: driftChecks(r), notes: driftNotes(h, r) };
        } finally {
          await h.close();
        }
      },
    });
  }
}

selectScenarios(scenarios, skip.length ? skip : undefined); // A renamed scenario must not run twice.
const selectedScenarios = selectScenarios(scenarios, only).filter(({ name }) => !skip.includes(name));
const stopFrontend = await ensureFrontend(BASE_URL, { handleSignals: false, bundled: true });
const executablePath = process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH || undefined;
const browser =
  BROWSER === "webkit"
    ? await (await import("../playwright-store-auto-webkit.mjs")).webkit.launch()
    : await chromium.launch({ ...(executablePath ? { executablePath } : {}), args: ["--enable-unsafe-swiftshader"] });
const results: Array<{ name: string; checks: Check[]; notes?: Record<string, unknown>; error?: string }> = [];
try {
  for (const scenario of selectedScenarios) {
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
