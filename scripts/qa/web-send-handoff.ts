#!/usr/bin/env bun
/**
 * Web send-handoff check: does a message the user sends stay on screen, in
 * one place and one shape, from the click until the transcript owns it?
 *
 * Drives the real SessionDetailPage in headless Chromium against a scripted
 * server (Playwright routes plus a mock workspace stream). Each scenario is
 * an ordering of server facts seen on real hosts: the POST answer, the
 * receipt's transcript link, a live thinking preview, and the ingest that
 * brings the user's row into the projection. Every animation frame records
 * each element that shows the sent text: what it is (outbox row or
 * transcript row), its header, its box, and a stable per-node identity.
 *
 *   bun scripts/qa/web-send-handoff.ts [--only=name,name] [--out=dir]
 *
 * The scripted server behaves as the real one does: the ingest that brings a
 * user row in links its receipt in the same transaction (unless the
 * delivery linked it already) and records the event's time on it, and every
 * read stamps a linked row with its send's request id (input_origin).
 *
 * Checks per scenario, all measured from the first frame that shows the text.
 * A scenario may send the same words twice; each send counts once it has
 * cleared the composer:
 *   gap frames        frames with fewer rows than sends              (budget 0)
 *   duplicate frames  frames with more rows than sends               (budget 0)
 *   remounts          new DOM nodes beyond one per send              (budget 0)
 *   shape changes     header changes other than the delivery status,
 *                     e.g. a time or origin label appearing late   (budget 0)
 *   max jump          largest frame-to-frame move of a row within
 *                     the transcript (scrolling is not a move)      (budget 2 px)
 *   above the reply   frames with a send drawn above the reply that
 *                     was streaming when it was sent               (budget 0)
 *
 * Output: results.json, frames-<scenario>.json, and a PNG strip of each
 * distinct frame state under --out (default /tmp/agents/web-send-handoff/<stamp>).
 */
import { chromium } from "../playwright-store-auto.mjs";
import { mkdirSync, writeFileSync } from "node:fs";
import path from "node:path";
import type { Browser, BrowserContext, Page, Route } from "playwright";
import { ensureFrontend, selectScenarios } from "../ui/frontend";
import {
  buildRailSessionsFixture,
  buildSessionProseIdleFixture,
  makeEvent,
  projectionEvent,
} from "../ui-fixtures/sessionDetailStress";

/** The live line's row (LiveLine.tsx): 38 px and the gap under it. */
const LIVE_LINE_PX = 46;
const arg = (name: string) => process.argv.find((a) => a.startsWith(`--${name}=`))?.split("=")[1];
const only = arg("only")?.split(",").filter(Boolean);
const stamp = new Date().toISOString().replace(/[-:]/g, "").slice(0, 15);
const outDir = arg("out") ?? path.join("/tmp/agents/web-send-handoff", stamp);
mkdirSync(outDir, { recursive: true });

const PORT = Number(process.env.WEB_STABILITY_PORT ?? 47299);
const BASE_URL = process.env.FRONTEND_URL ?? `http://127.0.0.1:${PORT}`;
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

const MESSAGE =
  '"Keep it correct for Claude." ok but make sure we arent tilting into just patching one provider. HANDOFF_TOKEN';
const TOKEN = "HANDOFF_TOKEN";
const REPLY = "Done: the turn list now reads user rows from the projection. REPLY_TOKEN";
const REPLY_TOKEN = "REPLY_TOKEN";

const INIT_SCRIPT = `
(() => {
  const NativeEventSource = window.EventSource;
  const instances = [];
  class MockEventSource {
    constructor(url, opts) {
      this.url = String(url);
      this.withCredentials = Boolean(opts && opts.withCredentials);
      this.readyState = 1;
      this.listeners = new Map();
      instances.push(this);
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
    return String(url).includes("/workspace/stream") ? new MockEventSource(url, opts) : new NativeEventSource(url, opts);
  };
  window.__emitWorkspaceChanged = (payload) => {
    for (const inst of instances) if (inst.readyState === 1) inst._dispatch("workspace_changed", payload);
  };
  window.__emitStreamEvent = (type, payload) => {
    for (const inst of instances) if (inst.readyState === 1) inst._dispatch(type, payload);
  };

  // Every element that shows the token, every frame. A WeakMap gives each DOM
  // node a stable id, so a remount (new key, new component) is a new id even
  // when it looks the same.
  const ids = new WeakMap();
  let nextId = 1;
  let token = null;
  let frames = [];
  let sampling = false;
  let t0 = 0;
  // Rows that showed the text before the send (an earlier identical message)
  // are not this send. Their nodes are remembered; a remount of one of them
  // would show up as a new node.
  let baseline = new Set();
  let ingestAt = null;
  let sent = 0;
  let wasEmpty = false;
  // A send is the composer going from text to empty. Playwright can fill it
  // and press Enter between two animation frames, so no sampled frame sees the
  // text and the send goes uncounted (2026-12-12: identical_text_twice's second
  // send read as a duplicate row). The input event records the text instead.
  window.addEventListener("input", (event) => {
    const target = event.target;
    if (target instanceof HTMLTextAreaElement && target.closest(".session-chat-composer") && target.value.trim() !== "") wasEmpty = false;
  }, true);
  const label = (el) => (el ? el.textContent.replace(/\\s+/g, " ").trim() : "");
  // The header without its delivery status and actions: the status word is
  // meant to change ("Sending…", "Delivered", then gone); the rest is the row's shape.
  const shape = (el) => {
    if (!el) return "";
    const copy = el.cloneNode(true);
    copy.querySelectorAll("[role=status], button, time").forEach((node) => node.remove());
    return label(copy);
  };
  function read() {
    const scroller = document.querySelector(".timeline-pane__list");
    const scrollerTop = scroller ? scroller.getBoundingClientRect().top : 0;
    const rows = Array.from(document.querySelectorAll(".timeline-pane__rows > *"));
    const shown = [];
    rows.forEach((el, index) => {
      if (!token || !(el.textContent || "").includes(token)) return;
      if (baseline.has(el)) return;
      if (!ids.has(el)) ids.set(el, nextId++);
      const r = el.getBoundingClientRect();
      shown.push({
        node: ids.get(el),
        kind: el.matches("[data-testid=session-outbox-row]") ? "outbox:" + el.getAttribute("data-outbox-state") : "transcript",
        head: shape(el.querySelector(".tl-msg__head")) + " | " + shape(el.querySelector(".tl-msg__meta")),
        status: label(el.querySelector(".tl-msg__meta [role=status], .tl-msg__head [role=status]")),
        fromEnd: rows.length - 1 - index,
        top: Math.round(r.top),
        // Position within the transcript: moves only when rows above it change.
        docTop: Math.round(r.top - scrollerTop + (scroller ? scroller.scrollTop : 0)),
        height: Math.round(r.height),
      });
    });
    const box = document.querySelector(".session-chat-composer textarea");
    const composerEmpty = box ? box.value.trim() === "" : false;
    if (composerEmpty && !wasEmpty) sent += 1;
    wasEmpty = composerEmpty;
    const reply = rows.find((el) => (el.textContent || "").includes("${REPLY_TOKEN}"));
    return {
      t: Math.round(performance.now() - t0),
      composerEmpty,
      sent,
      replyTop: reply ? Math.round(reply.getBoundingClientRect().top - scrollerTop + (scroller ? scroller.scrollTop : 0)) : null,
      ingestAt,
      scrollTop: scroller ? Math.round(scroller.scrollTop) : 0,
      scrollGap: scroller ? Math.round(scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop) : 0,
      tail: rows.slice(-3).map((el) => el.getAttribute("data-row-kind") || el.getAttribute("data-testid") || el.className.split(" ")[0]).join(","),
      shown,
    };
  }
  function tick() {
    if (!sampling) return;
    frames.push(read());
    requestAnimationFrame(tick);
  }
  window.__handoff = {
    start(t) {
      token = t;
      frames = [];
      ingestAt = null;
      sent = 0;
      wasEmpty = false;
      baseline = new Set(
        Array.from(document.querySelectorAll(".timeline-pane__rows > *")).filter((el) => (el.textContent || "").includes(t)),
      );
      t0 = performance.now();
      sampling = true;
      requestAnimationFrame(tick);
    },
    markIngest() { ingestAt = Math.round(performance.now() - t0); },
    stop() { sampling = false; frames.push(read()); return frames; },
  };
})();
`;

interface Shown {
  node: number;
  kind: string;
  head: string;
  status: string;
  docTop: number;
  fromEnd: number;
  top: number;
  height: number;
}
interface Frame {
  t: number;
  composerEmpty: boolean;
  /** Sends that have cleared the composer so far. */
  sent: number;
  /** Where the streamed reply's row is, when one is on screen. */
  replyTop: number | null;
  ingestAt: number | null;
  scrollTop: number;
  scrollGap: number;
  tail: string;
  shown: Shown[];
}
interface Check {
  name: string;
  value: number;
  budget: number;
  unit: string;
  pass: boolean;
}

/** One send as the scripted server knows it. */
interface SentInput {
  clientRequestId: string;
  postedAt: number;
  receipt: Record<string, unknown>;
  /** The id its transcript row gets (served event id == durable_event_id), once known. */
  eventId: number | null;
}

/**
 * One ordering of the server facts that follow a send, in ms after the POST
 * answers. Omitted facts never happen.
 */
interface Scenario {
  name: string;
  about: string;
  /** Receipt status in the POST answer: delivered already, or still delivering. */
  postStatus: "delivered" | "delivering";
  deliverAt?: number;
  /**
   * The delivery links the receipt to its event before the row is ingested
   * (an identity link: the provider named the input). Without it, the ingest
   * links it.
   */
  linkAt?: number;
  /** The reply's live thinking preview arrives on the stream. */
  thinkingAt?: number;
  /** The user's row enters the projection, linked, and the stream says "ingest". */
  ingestAt: number;
  /** The user's row's own time, after the send (default: the send's time). */
  eventLagMs?: number;
  /** Server time to answer a workspace/projection read. */
  fetchLatencyMs: number;
  /**
   * After an ingest wake the server pushes the newest rows (a projection_delta
   * frame, read in fetchLatencyMs), as the real stream does for the web
   * ("push", the default). "lost": the wake promises them but they never
   * come, so the client reads them over HTTP after its wait. "none": an
   * older server with no push.
   */
  push?: "push" | "lost" | "none";
  /** The same words were typed in the terminal a few seconds before the send. */
  repeatOfTypedRow?: boolean;
  /**
   * The send carries one image: attached in the composer, opened full screen
   * while typing, then followed as a thumbnail from the send row to the echo.
   */
  image?: boolean;
  /** The same words are sent again this long after the first send's POST answers. */
  againAt?: number;
  /** A reply is streaming when the user sends; it is saved at replyAt, timed after the send. */
  replyAt?: number;
  /** A steer into a running turn: the session is executing and the receipt's intent is steer. */
  steer?: boolean;
}

// Rows a pushed delta carries, as the server's PROJECTION_DELTA_WINDOW.
const PUSH_WINDOW = 40;
type Projection = { items: Array<{ event?: { id: number; cursor?: string } | null }>; total?: number } & Record<string, unknown>;

class Harness {
  context!: BrowserContext;
  page!: Page;
  fixture = buildSessionProseIdleFixture();
  workspace = structuredClone(this.fixture.workspace) as { projection: Projection } & Record<string, unknown>;
  sessionId = this.fixture.session.id as string;
  sent: SentInput[] = [];
  postedAt = 0;
  image = false;
  imageBytes: Buffer | null = null;
  /** What the image checks saw, outside the per-frame measurement. */
  imageChecks: Check[] = [];
  nextEventId = 990_000;
  log: Array<{ t: number; what: string }> = [];
  requested: string[] = [];
  dataRequested = (() => {
    let resolve!: () => void;
    const promise = new Promise<void>((r) => (resolve = r));
    return { promise, resolve };
  })();

  note(what: string) {
    this.log.push({ t: this.postedAt ? Date.now() - this.postedAt : -1, what });
  }

  json(route: Route, body: unknown) {
    return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(body) });
  }

  async open(browser: Browser, scenario: Scenario): Promise<void> {
    // A storage-v2 projection: a generation and a cursor per event, so the
    // client's delta reads and the pushed deltas both apply.
    const projection = this.workspace.projection;
    projection.generation_id = "gen-qa";
    projection.head_session_id = projection.head_session_id ?? this.sessionId;
    projection.has_more = false;
    projection.next_cursor = null;
    if (scenario.repeatOfTypedRow) {
      const ts = new Date(Date.now() - 3_000).toISOString();
      projection.items.push(projectionEvent(makeEvent(this.nextEventId++, "user", ts, { content_text: MESSAGE } as never), this.sessionId) as never);
    }
    for (const item of projection.items) if (item.event) item.event.cursor = `c-${item.event.id}`;
    if (scenario.steer) {
      // The session route and the workspace each carry the session.
      const activity = { state: "executing", raw_kind: "running", source: "claude_hook", observed_at: new Date().toISOString(), valid_until: null };
      for (const session of [this.fixture.session, this.workspace.session] as Array<{ session_state: Record<string, unknown> }>) {
        session.session_state.activity = activity;
      }
    }
    this.context = await browser.newContext({ viewport: { width: 1440, height: 900 }, reducedMotion: "reduce" });
    await this.context.addInitScript(INIT_SCRIPT);
    const base = `/api/timeline/sessions/${this.sessionId}`;
    await this.context.route(`${BASE_URL}/api/**`, async (route) => {
      const url = new URL(route.request().url());
      const p = url.pathname;
      const method = route.request().method();
      this.requested.push(`${method} ${p.replace(this.sessionId, ":id")}`);
      if (p === `${base}/workspace` || p === `${base}/projection`) this.dataRequested.resolve();
      if (p === base) return this.json(route, this.fixture.session);
      if (p === `${base}/thread`) return this.json(route, this.fixture.thread);
      if (p === `${base}/workspace` || p === `${base}/projection`) {
        // The server reads its state when the request arrives and answers later.
        const body = structuredClone(p.endsWith("/workspace") ? this.workspace : this.workspace.projection) as Record<string, unknown>;
        const cursor = url.searchParams.get("cursor");
        if (p.endsWith("/projection") && cursor) {
          const items = (body.items as Projection["items"]) ?? [];
          const at = items.findIndex((item) => item.event?.cursor === cursor);
          body.items = url.searchParams.get("anchor") === "tail" ? (at < 0 ? [] : items.slice(0, at)) : items.slice(at + 1);
          body.has_more = false;
        }
        if (p.endsWith("/projection")) this.note(cursor ? "GET projection delta" : "GET projection");
        this.stamp((p.endsWith("/workspace") ? (body.projection as Projection) : (body as Projection)).items);
        await sleep(scenario.fetchLatencyMs);
        return this.json(route, body);
      }
      if (p === `${base}/turns`) return this.json(route, this.fixture.turns);
      if (p === `${base}/subagents`) return this.json(route, { subagents: [] });
      if (p === `/api/sessions/${this.sessionId}/lock`) return this.json(route, { locked: false });
      if (p === `/api/sessions/${this.sessionId}/input` && method === "POST") {
        const body = JSON.parse(route.request().postData() ?? "{}");
        const answer = postAnswer(body.client_request_id, scenario.postStatus, [], scenario.steer ? "steer" : "auto");
        this.posted(body.client_request_id, answer.receipt);
        answer.body.queued = this.sent.map((input) => input.receipt);
        this.note(`POST answered (${scenario.postStatus})`);
        return this.json(route, answer.body);
      }
      if (p === `/api/sessions/${this.sessionId}/inputs-multipart` && method === "POST") {
        const form = route.request().postDataBuffer()?.toString("latin1") ?? "";
        const crid = /name="client_request_id"\r\n\r\n([^\r\n]+)/.exec(form)?.[1] ?? "missing";
        const answer = postAnswer(crid, scenario.postStatus, this.image ? [{ filename: "qa.webp", mime_type: "image/webp", byte_size: 1024, url: `/api/sessions/${this.sessionId}/input-attachments/${crid}/0` }] : [], scenario.steer ? "steer" : "auto");
        this.posted(crid, answer.receipt);
        answer.body.queued = this.sent.map((input) => input.receipt);
        this.note(`POST multipart answered (${scenario.postStatus})`);
        return this.json(route, answer.body);
      }
      if (p.startsWith(`/api/sessions/${this.sessionId}/input-attachments/`)) {
        this.note("GET server copy of the attachment");
        return route.fulfill({ status: 200, contentType: "image/png", body: this.imageBytes ?? Buffer.alloc(0) });
      }
      if (p === `/api/sessions/${this.sessionId}/inputs`) {
        const wanted = url.searchParams.get("client_request_id");
        const rows = this.sent.map((input) => input.receipt);
        this.note(wanted ? "GET receipt (exact)" : "GET receipts (list)");
        return this.json(route, wanted ? rows.filter((r) => r.client_request_id === wanted) : rows);
      }
      if (p === "/api/timeline/sessions") return this.json(route, buildRailSessionsFixture(this.fixture.session));
      if (p === "/api/auth/status") {
        return this.json(route, { authenticated: true, user: { id: 1, email: "qa@longhouse.ai", display_name: "QA", role: "admin" } });
      }
      if (p === "/api/auth/methods") return this.json(route, { google: false, password: false, sso: false, sso_url: null });
      if (p === "/api/auth/me") return this.json(route, { id: 1, email: "qa@longhouse.ai", name: "QA", role: "admin" });
      return this.json(route, {});
    });
    this.page = await this.context.newPage();
    this.page.on("pageerror", (err) => console.error("[pageerror]", err.message));
    // Setup, not the measurement: wait on the page's own signals, in order, so a
    // starved CI runner shows as a slow boot and a real render failure still fails.
    // 1. The app's module graph loaded (Vite transforms on demand, and a loaded
    //    runner can take longer than any fixed render budget to get here).
    await this.page.goto(`${BASE_URL}/timeline/${this.sessionId}`, { waitUntil: "load", timeout: 90_000 });
    // 2. The app asked for the session; only then is a missing row the app's fault.
    const stalled = async (stage: string) =>
      new Error(`${stage}; the app had requested: [${this.requested.join(", ")}]; page url ${this.page.url()}`);
    await Promise.race([
      this.dataRequested.promise,
      sleep(90_000).then(() => Promise.reject(undefined)),
    ]).catch(async () => {
      throw await stalled("the app never requested the session (it did not boot)");
    });
    // 3. Rendering the answer is the app's own work and keeps a tight budget.
    await this.page.locator('[data-testid="session-timeline-row"]').first().waitFor({ state: "visible", timeout: 15_000 })
      .catch(async (e) => { throw await stalled(`the session was requested but no row rendered (${(e as Error).message.split("\n")[0]})`); });
    await this.page.locator(".session-chat-composer textarea").waitFor({ state: "visible", timeout: 15_000 });
    await sleep(500);
  }

  async emit(payload: Record<string, unknown>) {
    await this.page.evaluate(
      (p) => (window as unknown as { __emitWorkspaceChanged: (p: unknown) => void }).__emitWorkspaceChanged(p),
      { session_id: this.sessionId, server_now_ms: Date.now(), ...payload },
    );
  }

  /** Server: a live thinking preview for the reply the send started. */
  async thinking(text: string) {
    const id = this.nextEventId++;
    await this.emit({
      change_kind: "transcript_preview",
      latest_event_id: id,
      transcript_preview: { event_id: id, kind: "thinking", text, event_origin: "live_provisional", timestamp: new Date().toISOString(), updated_at: new Date().toISOString() },
    });
  }

  /** Server: a send's POST answered. */
  posted(clientRequestId: string, receipt: Record<string, unknown>) {
    const postedAt = Date.now();
    this.sent.push({ clientRequestId, postedAt, receipt, eventId: null });
    if (!this.postedAt) this.postedAt = postedAt;
  }

  /**
   * As every read does: a user row whose receipt is linked to it carries the
   * send's request id (and, for a send with images, the images as data).
   */
  stamp(items: Projection["items"]) {
    for (const item of items) {
      const event = item.event as (Record<string, unknown> & { id: number }) | null | undefined;
      if (!event || event.role !== "user") continue;
      const input = this.sent.find((sent) => sent.receipt.durable_event_id === String(event.id));
      if (!input) continue;
      event.input_origin = {
        authored_via: "longhouse",
        origin: "user",
        client_request_id: input.clientRequestId,
        session_input_id: null,
        ...(this.image
          ? {
              attachments: [
                {
                  filename: "qa.webp",
                  mime_type: "image/webp",
                  byte_size: 1024,
                  url: `/api/sessions/${this.sessionId}/input-attachments/${input.clientRequestId}/0`,
                },
              ],
              attachment_count: 1,
            }
          : {}),
      };
    }
  }

  /** Server: a reply streams (the agent's last message, still being written). */
  replyId = 0;
  async replyPreview() {
    this.replyId = this.nextEventId++;
    await this.emit({
      change_kind: "transcript_preview",
      latest_event_id: this.replyId,
      transcript_preview: { event_id: this.replyId, kind: "reply", role: "assistant", text: REPLY, event_origin: "live_provisional", timestamp: new Date().toISOString(), updated_at: new Date().toISOString() },
    });
  }

  /** Server: the streamed reply is saved, timed after the send (it finished after it). */
  async saveReply(mode: "push" | "lost" | "none") {
    const event = makeEvent(this.nextEventId++, "assistant", new Date(Date.now() - 100).toISOString(), { content_text: REPLY } as never);
    await this.ingest(event, mode);
  }

  /** Server: the provider took the input. */
  deliver(input: SentInput) {
    input.receipt = { ...input.receipt, status: "delivered", delivery_status: "delivered" };
  }

  /** Server: the delivery names the input, so the receipt links before its row is ingested. */
  link(input: SentInput) {
    input.eventId ??= this.nextEventId++;
    input.receipt = { ...input.receipt, durable_event_id: String(input.eventId) };
  }

  /** Server time to answer a workspace/projection read. */
  fetchLatencyMs = 0;

  /** Server: ingest puts the user's row in the projection, links its receipt and records the row's time on it. */
  async ingestUserRow(input: SentInput, lagMs: number, mode: "push" | "lost" | "none") {
    const ts = new Date(input.postedAt + lagMs).toISOString();
    this.link(input);
    const event = makeEvent(input.eventId!, "user", ts, { content_text: MESSAGE } as never);
    input.receipt = { ...input.receipt, event_at: ts };
    await this.page.evaluate(() => (window as unknown as { __handoff: { markIngest: () => void } }).__handoff.markIngest());
    await this.ingest(event, mode);
  }

  async ingest(event: ReturnType<typeof makeEvent>, mode: "push" | "lost" | "none") {
    const id = (event as { id: number }).id;
    (event as { cursor?: string }).cursor = `c-${id}`;
    this.workspace.projection.items.push(projectionEvent(event, this.sessionId) as never);
    this.workspace.projection.total = this.workspace.projection.items.length;
    await this.emit({ change_kind: "ingest", latest_event_id: id, transcript_preview: null, ...(mode !== "none" ? { projection_delta: "follows" } : {}) });
    if (mode !== "push") return;
    // The server reads the newest rows beside the frame loop and pushes them.
    const snapshot = structuredClone(this.workspace.projection);
    this.stamp(snapshot.items);
    setTimeout(() => {
      const items = snapshot.items;
      const tail = items.slice(-PUSH_WINDOW);
      const anchorAt = tail.findIndex((item) => item.event?.cursor);
      if (anchorAt < 0) return;
      const delta = {
        ...snapshot,
        anchor_cursor: tail[anchorAt].event!.cursor,
        items: tail.slice(anchorAt + 1),
        has_more: false,
        next_cursor: null,
      };
      this.note("projection_delta pushed");
      void this.page
        .evaluate(
          (payload) => (window as unknown as { __emitStreamEvent: (t: string, p: unknown) => void }).__emitStreamEvent("projection_delta", payload),
          { session_id: this.sessionId, delta },
        )
        .catch(() => {});
    }, this.fetchLatencyMs);
  }

  /** Attach one image in the composer and open it full screen while typing. */
  async attachImage(outDir: string, name: string) {
    const b64 = await this.page.evaluate(() => {
      const canvas = document.createElement("canvas");
      canvas.width = 640;
      canvas.height = 400;
      const g = canvas.getContext("2d")!;
      g.fillStyle = "#e07a2f";
      g.fillRect(0, 0, 640, 400);
      g.fillStyle = "#fff";
      g.font = "bold 64px sans-serif";
      g.fillText("QA image", 170, 220);
      return canvas.toDataURL("image/png").split(",")[1];
    });
    this.imageBytes = Buffer.from(b64, "base64");
    const box = this.page.locator(".session-chat-composer textarea");
    await box.fill("half typed");
    await this.page.locator('input[type="file"]').first().setInputFiles({ name: "qa.png", mimeType: "image/png", buffer: this.imageBytes });
    const open = this.page.locator('[data-testid="attachment-tray-open"]').first();
    await open.waitFor({ state: "visible", timeout: 10_000 });
    await open.click();
    const lightbox = this.page.locator('[data-testid="image-lightbox"]');
    const opened = await shownFullScreen(this.page);
    await this.page.screenshot({ path: path.join(outDir, `${name}-draft-lightbox.png`) });
    await this.page.keyboard.press("Escape");
    const closed = await lightbox.waitFor({ state: "detached", timeout: 3_000 }).then(() => true, () => false);
    const draftKept = (await box.inputValue()) === "half typed";
    this.imageChecks.push(
      le("draft opens full screen", opened ? 0 : 1, 0, "bool"),
      le("Escape closes it", closed ? 0 : 1, 0, "bool"),
      le("draft text kept", draftKept ? 0 : 1, 0, "bool"),
    );
  }

  /** Which images the rows showing the token draw, and where from. */
  async thumbs(): Promise<Array<{ kind: string; srcs: string[] }>> {
    return this.page.evaluate((token) =>
      Array.from(document.querySelectorAll(".timeline-pane__rows > *"))
        .filter((el) => (el.textContent || "").includes(token))
        .map((el) => ({
          kind: el.matches("[data-testid=session-outbox-row]") ? "outbox" : "transcript",
          srcs: Array.from(el.querySelectorAll("img")).map((img) => (img as HTMLImageElement).complete && (img as HTMLImageElement).naturalWidth > 0 ? img.getAttribute("src") ?? "" : `unloaded:${img.getAttribute("src")}`),
        })), TOKEN);
  }

  async send() {
    await this.page.locator(".session-chat-composer textarea").fill(MESSAGE);
    await this.page.evaluate((t) => (window as unknown as { __handoff: { start: (t: string) => void } }).__handoff.start(t), TOKEN);
    await this.page.locator(".session-chat-composer textarea").press("Enter");
  }

  /** Send the same words again, and wait for that POST to answer. */
  async sendAgain() {
    const before = this.sent.length;
    await this.page.locator(".session-chat-composer textarea").fill(MESSAGE);
    await this.page.locator(".session-chat-composer textarea").press("Enter");
    const deadline = Date.now() + 5_000;
    while (this.sent.length === before && Date.now() < deadline) await sleep(5);
    if (this.sent.length === before) throw new Error("the second send never reached POST /input");
  }

  async stop(): Promise<Frame[]> {
    return this.page.evaluate(() => (window as unknown as { __handoff: { stop: () => Frame[] } }).__handoff.stop());
  }

  async close() {
    await this.context?.close();
  }
}

/** The full-screen viewer is open and its picture has loaded and has a size on screen. */
async function shownFullScreen(page: Page): Promise<boolean> {
  return page
    .waitForFunction(
      () => {
        const img = document.querySelector('[data-testid="image-lightbox"] img') as HTMLImageElement | null;
        if (!img || !img.complete || img.naturalWidth === 0) return false;
        const box = img.getBoundingClientRect();
        return box.width > 100 && box.height > 100 && getComputedStyle(img).visibility !== "hidden";
      },
      undefined,
      { timeout: 3_000 },
    )
    .then(() => true, async () => {
      const seen = await page.evaluate(() => {
        const img = document.querySelector('[data-testid="image-lightbox"] img') as HTMLImageElement | null;
        if (!img) return "no lightbox image";
        const box = img.getBoundingClientRect();
        return `src=${img.getAttribute("src")} complete=${img.complete} natural=${img.naturalWidth}x${img.naturalHeight} box=${Math.round(box.width)}x${Math.round(box.height)} opacity=${getComputedStyle(img).opacity}`;
      });
      console.error(`[image] lightbox picture not shown: ${seen}`);
      return false;
    });
}

function postAnswer(
  clientRequestId: string,
  status: "delivered" | "delivering",
  attachments: Array<Record<string, unknown>> = [],
  intent: "auto" | "steer" = "auto",
) {
  const receipt: Record<string, unknown> = {
    id: null,
    live_input_id: "live-input-1",
    client_request_id: clientRequestId,
    durable_event_id: null,
    origin: "user",
    text: MESSAGE,
    intent,
    status,
    disposition: "accepted",
    delivery_status: status,
    last_error: null,
    created_at: new Date().toISOString(),
    attachments,
    turn: null,
  };
  return {
    receipt,
    body: {
      disposition: "accepted",
      outcome: status === "delivered" ? "sent" : "unknown",
      input_id: null,
      live_input_id: "live-input-1",
      client_request_id: clientRequestId,
      intent,
      turn: null,
      // The real POST answers with the session's recent receipts, this one
      // included (the route handler fills in the others).
      queued: [receipt],
    },
  };
}

type Step = { at: number; what: string; apply(h: Harness): Promise<void> | void };

/** The server facts after the first POST answers, in ms; a second send's facts follow its own send. */
function steps(s: Scenario): Step[] {
  const out: Step[] = [];
  const push = s.push ?? "push";
  if (s.replyAt != null) out.push({ at: s.replyAt, what: "streamed reply saved", apply: (h) => h.saveReply(push) });
  if (s.thinkingAt != null) out.push({ at: s.thinkingAt, what: "thinking preview", apply: (h) => h.thinking("Checking how the turn list reads user rows…") });
  const offsets = s.againAt != null ? [0, s.againAt] : [0];
  offsets.forEach((offset, index) => {
    const tag = offsets.length > 1 ? ` (send ${index + 1})` : "";
    const input = (h: Harness) => h.sent[index];
    if (index > 0) out.push({ at: offset, what: "the same words sent again", apply: (h) => h.sendAgain() });
    if (s.deliverAt != null) out.push({ at: offset + s.deliverAt, what: `receipt delivered${tag}`, apply: (h) => h.deliver(input(h)) });
    if (s.linkAt != null) out.push({ at: offset + s.linkAt, what: `receipt linked at delivery${tag}`, apply: (h) => h.link(input(h)) });
    out.push({ at: offset + s.ingestAt, what: `user row ingested and linked${tag}`, apply: (h) => h.ingestUserRow(input(h), s.eventLagMs ?? 0, push) });
  });
  return out.sort((a, b) => a.at - b.at);
}

const named: Scenario[] = [
  {
    name: "helm_thinking_before_ingest",
    about:
      "david010 2026-11-15 01:55 (session 60e0cd2a): Claude Helm send. Receipt delivered and linked within a second; the reply's thinking streams before the user's row is ingested.",
    postStatus: "delivered",
    linkAt: 300,
    thinkingAt: 400,
    ingestAt: 1600,
    fetchLatencyMs: 150,
  },
  {
    name: "delivering_then_linked_slow_read",
    about: "POST answers while delivery is in flight; delivered and linked at 900 ms; the ingest wake lands at 1500 ms but the projection read takes 900 ms.",
    postStatus: "delivering",
    deliverAt: 900,
    linkAt: 900,
    thinkingAt: 1000,
    ingestAt: 1500,
    fetchLatencyMs: 900,
  },
  {
    name: "linked_at_ingest",
    about:
      "No link at delivery (a provider that names no input, e.g. Cursor): the ingest that brings the row links the receipt in the same transaction, so the row arrives stamped and the receipt read that shows the link comes after it.",
    postStatus: "delivered",
    thinkingAt: 1100,
    ingestAt: 500,
    fetchLatencyMs: 150,
  },
  {
    name: "repeated_text_after_typed_row",
    about:
      "The same words ('yes') were typed in the terminal 3 s earlier. The new send's echo is tied to it by id alone; the older row must not be taken for it.",
    postStatus: "delivered",
    thinkingAt: 400,
    ingestAt: 1600,
    fetchLatencyMs: 150,
    repeatOfTypedRow: true,
  },
  {
    name: "push_lost_http_fallback",
    about: "The server marks the ingest wake 'projection_delta follows' but the pushed rows never arrive; the client reads them over HTTP after its wait.",
    postStatus: "delivered",
    linkAt: 300,
    thinkingAt: 400,
    ingestAt: 1600,
    fetchLatencyMs: 150,
    push: "lost",
  },
  {
    name: "image_send",
    about:
      "A send with one image: the draft thumbnail opens full screen mid-typing; the send row draws the picture at once, and the echo keeps the same bytes instead of reloading them.",
    postStatus: "delivered",
    linkAt: 300,
    thinkingAt: 400,
    ingestAt: 1600,
    fetchLatencyMs: 150,
    image: true,
  },
  {
    name: "stop_hook_steer_linked_before_tail_read",
    about:
      "David's report 2026-12-08: a message sent while the agent's last reply was still being written. Claude reads the steer at its Stop hook, after the reply is saved, so the user's row is newer than the reply. The receipt reads delivered and linked while the tail read is still out (900 ms, no push). The send must stay below the reply throughout.",
    postStatus: "delivering",
    replyAt: 700,
    deliverAt: 1500,
    ingestAt: 1500,
    eventLagMs: 1400,
    fetchLatencyMs: 900,
    push: "none",
  },
  {
    name: "stop_hook_steer_unlinked_while_running",
    about:
      "David's report 2026-12-08, before the row is written: a steer sent while the agent's last reply is still being written is delivered (queued for Claude's Stop hook) but has no row yet. The reply is saved at 700 ms; Claude reads the steer at Stop and its row is ingested, and linked, at 3000 ms. The session runs throughout, so the send waits below the reply and never at its send time above it.",
    postStatus: "delivered",
    steer: true,
    replyAt: 700,
    ingestAt: 3000,
    eventLagMs: 2900,
    fetchLatencyMs: 150,
  },
  {
    name: "identical_text_twice",
    about:
      "The same words sent twice, 0.6 s apart. Each receipt links to its own row by id, so each send hands off to its own echo: two rows throughout, never one or three, and neither moves.",
    postStatus: "delivered",
    linkAt: 300,
    againAt: 600,
    thinkingAt: 400,
    ingestAt: 1600,
    fetchLatencyMs: 150,
  },
];

// --sweep: every combination of when each fact lands. The rule must hold for
// all of them, not only the orderings someone thought to write down.
function sweep(): Scenario[] {
  const out: Scenario[] = [];
  for (const postStatus of ["delivered", "delivering"] as const)
    for (const linkAt of [300, 1200, undefined])
      for (const thinkingAt of [400, undefined])
        for (const ingestAt of [150, 900, 2600])
          for (const fetchLatencyMs of [50, 800]) {
            // A delivery-time link only lands before the row is ingested.
            if (linkAt != null && linkAt >= ingestAt) continue;
            const deliverAt = postStatus === "delivering" ? Math.min(linkAt ?? 700, 700) : undefined;
            out.push({
              name: `sweep_${postStatus}_link${linkAt ?? "atingest"}_think${thinkingAt ?? "none"}_ingest${ingestAt}_read${fetchLatencyMs}`,
              about: "generated ordering",
              postStatus,
              deliverAt,
              linkAt,
              thinkingAt,
              ingestAt,
              fetchLatencyMs,
              // Rotates through push, lost push and no push.
              push: (["push", "lost", "none"] as const)[out.length % 3],
            });
          }
  return out;
}
const scenarios = process.argv.includes("--sweep") ? sweep() : named;

function le(name: string, value: number, budget: number, unit: string): Check {
  return { name, value, budget, unit, pass: value <= budget };
}

function judge(frames: Frame[]): { checks: Check[]; story: string[] } {
  const first = frames.findIndex((f) => f.shown.length > 0);
  const tail = first < 0 ? [] : frames.slice(first);
  let gaps = 0;
  let dups = 0;
  let aboveReply = 0;
  // Per send, by its place on screen (first sent is highest): its header
  // labels, its last position, and the node drawing it.
  const jumps: number[] = [];
  const heads: string[][] = [];
  const prevTop: Array<number | null> = [];
  const wasUnderLine: boolean[] = [];
  const nodes = new Set<number>();
  const story: string[] = [];
  let lastSig = "";
  let sends = 0;
  // The composer clears in the same frame the row appears; a frame with an
  // empty composer and no row is the message vanishing for a moment.
  const cleared = frames.findIndex((f) => f.composerEmpty);
  const blank = cleared < 0 ? 0 : frames.slice(cleared, first < 0 ? undefined : first).length;
  // Advisory: ingest to the transcript row showing (the row's head names the
  // ask time, not the pending status word).
  const ingestAt = frames.findLast((f) => f.ingestAt != null)?.ingestAt ?? null;
  const echoed = ingestAt == null ? undefined : frames.find((f) => f.t >= ingestAt && f.shown.length >= 1 && f.shown.every((s) => !s.status));
  const echoMs = ingestAt == null || !echoed ? null : echoed.t - ingestAt;
  for (const f of tail) {
    sends = Math.max(sends, f.sent);
    if (f.shown.length < f.sent) gaps += 1;
    if (f.shown.length > f.sent) dups += 1;
    if (f.replyTop != null && f.shown.some((s) => s.docTop < f.replyTop!)) aboveReply += 1;
    for (const s of f.shown) nodes.add(s.node);
    if (f.shown.length === f.sent) {
      [...f.shown].sort((a, b) => a.docTop - b.docTop).forEach((one, i) => {
        const head = one.head.replace(/\d{1,2}:\d{2}( [AP]M)?/, "<time>");
        heads[i] ??= [];
        if (heads[i].at(-1) !== head) heads[i].push(head);
        const was = prevTop[i] ?? null;
        // A message sent while the agent works waits under the live line and goes above it once read: the one move it makes.
        const tail = f.tail.split(",");
        const isUnderLine = tail.includes("live-line") && tail.indexOf("live-line") < tail.length - 1 - one.fromEnd;
        const crossed = wasUnderLine[i] === true && !isUnderLine ? LIVE_LINE_PX : 0;
        if (was !== null) jumps[i] = Math.max(jumps[i] ?? 0, Math.abs(one.docTop - was + crossed));
        prevTop[i] = one.docTop;
        wasUnderLine[i] = isUnderLine;
      });
    }
    const sig = f.shown.length === 0 ? "(nothing)" : f.shown.map((s) => `#${s.node} ${s.kind} "${s.head}"${s.status ? ` [${s.status}]` : ""} y=${s.docTop} h=${s.height} fromEnd=${s.fromEnd}`).join(" + ");
    const full = `${sig}${f.replyTop != null ? `   reply y=${f.replyTop}` : ""}`;
    if (full !== lastSig) story.push(`${String(f.t).padStart(5)}ms  ${full}   [tail ${f.tail}]`);
    lastSig = full;
  }
  if (first < 0) story.push("the sent text never appeared");
  story.push(`echo: ${echoMs == null ? "not seen" : `${echoMs} ms from ingest to transcript row`} (advisory)`);
  return {
    checks: [
      le("appeared", first < 0 ? 1 : 0, 0, "bool"),
      le("cleared, no row", blank, 0, "frames"),
      le("gap frames", gaps, 0, "frames"),
      le("duplicate frames", dups, 0, "frames"),
      le("remounts", Math.max(0, nodes.size - Math.max(1, sends)), 0, "nodes"),
      le("shape changes", heads.reduce((sum, labels) => sum + Math.max(0, labels.length - 1), 0), 0, "labels"),
      le("max row jump", Math.max(0, ...jumps.filter((j) => j != null)), 2, "px"),
      le("above the reply", aboveReply, 0, "frames"),
    ],
    story,
  };
}

const selectedScenarios = selectScenarios(scenarios, only);
const stopFrontend = await ensureFrontend(BASE_URL, { handleSignals: false });
let browser: Browser | null = null;
const results: Array<{ name: string; about: string; checks: Check[]; story: string[]; server: unknown[]; error?: string }> = [];
try {
  // PLAYWRIGHT_CHROMIUM_EXECUTABLE: use an already-installed Chromium when the
  // pinned one is not downloaded.
  browser = await chromium.launch({
    args: ["--enable-unsafe-swiftshader"],
    executablePath: process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE || undefined,
  });
  for (const scenario of selectedScenarios) {
    const h = new Harness();
    try {
      h.fetchLatencyMs = scenario.fetchLatencyMs;
      h.image = Boolean(scenario.image);
      await h.open(browser, scenario);
      if (h.image) await h.attachImage(outDir, scenario.name);
      if (scenario.replyAt != null) {
        await h.replyPreview();
        await h.page.getByText(REPLY_TOKEN).first().waitFor({ state: "visible", timeout: 5_000 });
      }
      await h.send();
      const deadline = Date.now() + 5_000;
      while (!h.postedAt && Date.now() < deadline) await sleep(5);
      if (!h.postedAt) throw new Error("the send never reached POST /input");
      if (!process.argv.includes("--sweep")) {
        // A frame of the send before the transcript has it, to look at.
        await sleep(120);
        await h.page.screenshot({ path: path.join(outDir, `${scenario.name}-pending.png`) });
      }
      if (h.image) {
        const pending = await h.thumbs();
        const row = pending.find((r) => r.kind === "outbox");
        h.imageChecks.push(le("send row draws image", row?.srcs.some((s) => s.startsWith("blob:")) ? 0 : 1, 0, "bool"));
        h.note(`send row images: ${JSON.stringify(pending)}`);
      }
      for (const step of steps(scenario)) {
        const wait = h.postedAt + step.at - Date.now();
        if (wait > 0) await sleep(wait);
        h.note(step.what);
        await step.apply(h);
      }
      await sleep(3_000);
      const frames = await h.stop();
      await h.page.screenshot({ path: path.join(outDir, `${scenario.name}-final.png`) });
      if (h.image) {
        const final = await h.thumbs();
        h.note(`echo row images: ${JSON.stringify(final)}`);
        const echo = final.find((r) => r.kind === "transcript");
        h.imageChecks.push(le("echo keeps local bytes", echo?.srcs.length && echo.srcs.every((s) => s.startsWith("blob:")) ? 0 : 1, 0, "bool"));
        const thumb = h.page.locator(".timeline-pane__rows .tl-media__item").last();
        await thumb.click();
        const opened = await shownFullScreen(h.page);
        await h.page.screenshot({ path: path.join(outDir, `${scenario.name}-echo-lightbox.png`) });
        h.imageChecks.push(le("echo opens full screen", opened ? 0 : 1, 0, "bool"));
        await h.page.keyboard.press("Escape");
      }
      writeFileSync(path.join(outDir, `frames-${scenario.name}.json`), JSON.stringify(frames));
      const { checks, story } = judge(frames);
      results.push({ name: scenario.name, about: scenario.about, checks: [...checks, ...h.imageChecks], story, server: h.log });
    } catch (error) {
      results.push({ name: scenario.name, about: scenario.about, checks: [], story: [], server: h.log, error: String((error as Error).stack ?? error) });
    } finally {
      await h.close();
    }
  }
} finally {
  await browser?.close();
  await stopFrontend();
}

let failed = 0;
for (const r of results) {
  console.log(`\n== ${r.name}\n   ${r.about}`);
  if (r.error) {
    failed += 1;
    console.log(`   ERROR ${r.error.split("\n").slice(0, 4).join("\n   ")}`);
    continue;
  }
  console.log("   server:", r.server.map((s) => `${(s as { t: number }).t}ms ${(s as { what: string }).what}`).join(" | "));
  console.log("   what the screen showed:");
  for (const line of r.story) console.log(`     ${line}`);
  for (const c of r.checks) {
    if (!c.pass) failed += 1;
    console.log(`   ${c.pass ? "ok  " : "FAIL"} ${c.name.padEnd(18)} ${String(c.value).padStart(6)} ${c.unit} (budget <= ${c.budget})`);
  }
}
writeFileSync(path.join(outDir, "results.json"), JSON.stringify({ results, failed }, null, 2));
console.log(`\nResults: ${path.join(outDir, "results.json")}`);
process.exit(failed > 0 ? 1 : 0);
