/** Plays one tape against the real SessionDetailPage and samples every frame. */
import "../../playwright-store-auto.mjs";
import type { Browser, BrowserContext, Page, Route } from "playwright";
import { buildRailSessionsFixture, buildSessionProseIdleFixture } from "../../ui-fixtures/sessionDetailStress";
import { withServedSignal } from "../../ui-fixtures/timelineCardStress";
import { TAPE_EPOCH, type Item, type Step, type Tape } from "./tape";

export const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
const PUSH_WINDOW = 40;
const FETCH_MS = 120;

/** Tones that are not "idle", as the server mints them. */
const PRESENT_TONE: Record<string, string> = { executing: "running", thinking: "thinking", delegated_work: "active", needs_answer: "blocked", needs_approval: "blocked", provider_auth_required: "blocked", stalled: "stalled", activity_unknown: "unknown", closed: "closed" };

export interface RowSample { node: number; kind: string; /** The send state of a message the transcript does not hold yet. */ send?: string; text: string; count: number; top: number; height: number }
export interface TurnEndSample { outcome: string; tone: string; text: string }
export interface Frame {
  t: number;
  rows: RowSample[];
  dock: number;
  live: string;
  /** Height of the line that closes the transcript, when there is one. */
  lineHeight?: number;
  composerHead?: string;
  usage?: string;
  headerHeight?: number;
  syncWarning?: boolean;
  turnEnds?: TurnEndSample[];
  /** Row ids of calls drawn as still running on rows of their own. */
  pending?: string[];
  /** Calls drawn as still running, on their own rows or counted by a work row. */
  running?: number;
  gap: number;
  scrollTop: number;
}
export interface Played { frames: Frame[]; truth: Array<{ t: number; step: Step }> }

const INIT = `
(() => {
  const Native = window.EventSource;
  const all = [];
  let down = false;
  // Set only by tapes that restart the host: the server process the stream is attached to.
  const connected = () => ({ session_id: "x", server_now_ms: Date.now(), ...(window.__epoch ? { runtime_epoch: window.__epoch, admission: "open" } : {}) });
  class Mock {
    constructor(url) { this.url = String(url); this.readyState = down ? 0 : 1; this.listeners = new Map(); all.push(this);
      setTimeout(() => { if (!down) this.emit("connected", connected()); }, 10); }
    addEventListener(type, fn) { const s = this.listeners.get(type) || new Set(); s.add(fn); this.listeners.set(type, s); }
    removeEventListener(type, fn) { this.listeners.get(type)?.delete(fn); }
    close() { this.readyState = 2; }
    emit(type, payload) { const ev = new MessageEvent(type, { data: JSON.stringify(payload) }); for (const fn of this.listeners.get(type) || []) fn(ev); if (type === "error") this.onerror?.(new Event("error")); }
  }
  window.EventSource = function (url, o) { return String(url).includes("/workspace/stream") ? new Mock(url) : new Native(url, o); };
  window.EventSource.CLOSED = 2; window.EventSource.OPEN = 1; window.EventSource.CONNECTING = 0;
  window.__stream = {
    emit(type, payload) { if (down) return; for (const s of all) if (s.readyState === 1) s.emit(type, payload); },
    drop() { down = true; for (const s of all) if (s.readyState === 1) { s.readyState = 0; s.emit("error", {}); } },
    back() { down = false; for (const s of all) if (s.readyState === 0) { s.readyState = 1; s.emit("connected", connected()); } },
    restart(epoch) { this.drop(); window.__epoch = epoch; this.back(); },
  };
  const ids = new WeakMap(); let next = 1; let frames = []; let on = false; let t0 = 0;
  const flat = (el) => (el ? el.textContent.replace(/\\s+/g, " ").trim() : "");
  function read() {
    const list = document.querySelector(".timeline-pane__list");
    const rows = Array.from(document.querySelectorAll(".timeline-pane__rows > *")).map((el) => {
      if (!ids.has(el)) ids.set(el, next++);
      const r = el.getBoundingClientRect();
      const kind = el.getAttribute("data-row-kind") || el.querySelector("[data-row-kind]")?.getAttribute("data-row-kind") || el.getAttribute("data-testid") || el.className.split(" ")[0];
      const count = Number(el.getAttribute("data-action-count") ?? (kind === "activity-group" ? (flat(el).match(/\\d+/) || [0])[0] : 0));
      const send = (el.hasAttribute("data-outbox-state") ? el : el.querySelector("[data-outbox-state]"))?.getAttribute("data-outbox-state") || undefined;
      return { node: ids.get(el), kind, send, text: flat(el).slice(0, 4000), count, top: r.top, height: r.height };
    });
    // What the agent is on: the line that closes the transcript, without the text fading out of it.
    const line = document.querySelector("[data-testid=session-live-line]");
    const live = line?.querySelector(".tl-live__row:not(.is-leaving)");
    // Calls drawn as still running: the live line's, rows of their own, and the "N running" of closed work rows.
    const loose = Array.from(document.querySelectorAll('.timeline-pane__rows [data-status="pending"][id]')).filter((el) => !el.closest(".tl-work"));
    const inLine = line?.getAttribute("data-step") === "tool" ? 1 + (parseInt((flat(live).match(/\\+(\\d+) more running/) || [])[1], 10) || 0) : 0;
    const pending = loose.map((el) => el.id);
    const running = loose.length + inLine + Array.from(document.querySelectorAll(".timeline-pane__rows .tl-work__running")).reduce((n, el) => n + (parseInt(el.textContent, 10) || 0), 0);
    const dock = document.querySelector(".timeline-pane__dock");
    // The plan is its own row in the dock: it comes with the agent's first plan and stays.
    // When the status strip floats above the dock (position: absolute), the plan does not
    // contribute to the dock's height, so nothing is subtracted.
    const plan = dock?.querySelector(".session-plan");
    const strip = plan?.closest(".session-status-strip");
    const planFloats = Boolean(strip && getComputedStyle(strip).position === "absolute");
    const planHeight = plan && !planFloats ? plan.getBoundingClientRect().height + (parseFloat(getComputedStyle(plan.parentElement).rowGap) || 0) : 0;
    const head = document.querySelector("[data-testid=session-chat-composer-head]");
    const turnEnds = Array.from(document.querySelectorAll("[data-testid=session-turn-end]")).map((el) => ({
      outcome: el.getAttribute("data-turn-outcome") || "",
      tone: el.getAttribute("data-turn-tone") || "",
      text: flat(el),
    }));
    return { t: performance.now() - t0, rows, dock: dock ? dock.getBoundingClientRect().height - planHeight : 0, live: flat(live), lineHeight: line?.querySelector(".tl-live__line")?.getBoundingClientRect().height,
      composerHead: flat(head), turnEnds, pending, running,
      headerHeight: document.querySelector("[data-testid=session-timeline-header]")?.getBoundingClientRect().height,
      syncWarning: Boolean(document.querySelector("[data-testid=session-sync-warning-banner]")),
      usage: flat(document.querySelector("[data-testid=session-usage]")),
      gap: list ? list.scrollHeight - list.clientHeight - list.scrollTop : 0, scrollTop: list ? list.scrollTop : 0 };
  }
  function tick() { if (!on) return; frames.push(read()); requestAnimationFrame(tick); }
  window.__film = { start() { frames = []; t0 = performance.now(); on = true; requestAnimationFrame(tick); }, stop() { on = false; frames.push(read()); return frames; } };
})();`;

type Win = { __stream: { emit(t: string, p: unknown): void; drop(): void; back(): void; restart(epoch: string): void }; __film: { start(): void; stop(): Frame[] } };

export class Player {
  context!: BrowserContext;
  page!: Page;
  fixture = buildSessionProseIdleFixture();
  sessionId = this.fixture.session.id as string;
  workspace = structuredClone(this.fixture.workspace) as Record<string, any>;
  subagents: Array<Record<string, unknown>> = [];
  receipt: Record<string, unknown> | null = null;
  requestId: string | null = null;
  seq = 1;
  /** The transcript revision the host serves (tapes with `revisions`). */
  revision = 1;
  /** The render generation the host serves; a rebuild moves it on and mints every row a new cursor. */
  generation = 1;
  /** Generations made by a rebuild that moved every row: no older cursor reads in them. */
  movedGenerations: number[] = [];
  t0 = 0;
  fetchMs = FETCH_MS;
  tailSettleMs = 1_800;

  constructor(readonly tape: Tape, readonly viewport = { width: 1440, height: 900 }, options?: { fast?: boolean }) {
    if (options?.fast) {
      this.fetchMs = 15;
      this.tailSettleMs = 450;
    }
    if (Array.isArray(tape.subagents)) {
      this.subagents = structuredClone(tape.subagents);
    }
    const p = this.workspace.projection;
    const isSnapshotTape = tape.steps.some((entry) => entry.step.kind === "workspace_snapshot");
    if (isSnapshotTape || tape.fresh) {
      p.items = [...tape.before];
    } else {
      p.items.push(...tape.before);
    }
    p.generation_id = `gen-replay-${this.generation}`;
    p.head_session_id ??= this.sessionId;
    p.has_more = false;
    p.next_cursor = null;
    this.workspace.session.provider = tape.provider;
    for (const item of p.items) this.prepare(item);
    p.total = p.items.length;
    if (tape.revisions) p.transcript_revision = this.revision;
    this.setActivity({ kind: "activity", state: "quiescent" });
  }

  prepare(item: Item) {
    if (!item.event) return;
    (item.event as any).cursor = `c${this.generation}-${item.event.id}`;
    item.session_id = this.sessionId;
  }

  /**
   * The cursor as the host reads it now. A cursor from an older generation reads where its row is in this one, as
   * the Runtime Host does when the row kept its place (zerg/routers/agents_storage_v2.py, stale cursors); null is a
   * cursor the host refuses with 409 stale_generation.
   */
  currentCursor(cursor: string): string | null {
    const match = /^c(\d+)-(.*)$/.exec(cursor);
    if (!match) return null;
    const generation = Number(match[1]);
    if (generation === this.generation) return cursor;
    if (this.movedGenerations.some((moved) => moved > generation)) return null;
    const held = (this.workspace.projection.items as Item[]).find((item) => String(item.event?.id) === match[2]);
    return (held?.event as any)?.cursor ?? null;
  }

  setActivity(step: Extract<Step, { kind: "activity" }>) {
    const now = new Date().toISOString();
    const until = new Date(Date.now() + 600_000).toISOString();
    const working = step.state !== "quiescent";
    const session = this.workspace.session;
    const base = session.session_state;
    const agents = step.agents ?? [];
    const label = step.state === "executing" ? (step.agents?.length ? step.headline! : "Running a command") : working ? "Thinking" : "Idle";
    session.session_state = withServedSignal({
      ...base,
      activity: { state: step.state, raw_kind: step.state === "executing" ? "running" : step.state === "thinking" ? "thinking" : "idle", tool: step.state === "executing" ? "Bash" : null, source: "claude_hook", observed_at: now, valid_until: working ? until : null },
      turn: working
        ? { started_at: base.turn?.started_at ?? now, active_call_count: step.state === "executing" && step.headline && !agents.length ? 1 : 0,
            lead_call: step.state === "executing" && step.headline && !agents.length ? { tool_call_id: "lead", tool: "Bash", status: "Running a command", headline: step.headline, started_at: now } : null }
        : null,
      delegation: { ...base.delegation, state: agents.length ? "pending" : "none", count: agents.length, kinds: agents.length ? { subagent: agents.length } : {}, observed_at: working && !step.agents ? (base.delegation?.observed_at ?? null) : now, valid_until: agents.length ? until : null,
        items: agents.map((name, i) => ({ id: `agent-${name}`, kind: "subagent", status: "running", description: name, first_observed_at: now, started_at: now, last_activity_at: now, session_id: null, tool_calls: i + 1 })) },
      pending_interaction: null,
      presentation: { ...base.presentation, primary: { key: working ? step.state : "idle", label, tone: step.state === "executing" ? "running" : working ? "thinking" : "idle", observed_at: now } },
    });
    if (step.present) session.session_state = withServedSignal({ ...session.session_state, presentation: { ...base.presentation, primary: { key: step.present, label: step.present.replaceAll("_", " "), tone: PRESENT_TONE[step.present] ?? "idle", observed_at: now } } });
    if (step.waitsOn) {
      session.session_state = withServedSignal({
        ...session.session_state,
        delegation: { ...session.session_state.delegation, state: "pending", count: 1, kinds: { shell: 1 }, blocks_parent: true, observed_at: now, valid_until: until,
          items: [{ ...step.waitsOn, kind: "shell", status: "running", first_observed_at: now, started_at: now, last_activity_at: now, session_id: null }] },
        presentation: { ...base.presentation, primary: { key: "delegated_work", label: "Waiting on 1 command", tone: "active", observed_at: now } },
      });
    }
    if (step.planTotal) {
      session.checklist = { state: step.planDone === step.planTotal ? "complete" : "active", current_title: `Step ${step.planDone}`, counts: { done: step.planDone, total: step.planTotal },
        items: Array.from({ length: step.planTotal }, (_, i) => ({ id: `${i}`, title: `Step ${i}`, status: i < step.planDone! ? "completed" : i === step.planDone ? "in_progress" : "pending" })) };
    }
  }

  async open(browser: Browser, baseUrl: string) {
    this.context = await browser.newContext({ viewport: this.viewport, reducedMotion: "reduce" });
    if (this.tape.steps.some(({ step }) => step.kind === "restart")) await this.context.addInitScript("window.__epoch = 'epoch-1';");
    await this.context.addInitScript(INIT);
    const base = `/api/timeline/sessions/${this.sessionId}`;
    const json = (route: Route, body: unknown) => route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(body) });
    await this.context.route(`${baseUrl}/api/**`, async (route) => {
      const url = new URL(route.request().url());
      const p = url.pathname;
      if (p === base) return json(route, this.workspace.session);
      if (p === `${base}/thread`) return json(route, this.fixture.thread);
      if (p === `${base}/workspace` || p === `${base}/projection`) {
        const body = structuredClone(p.endsWith("/workspace") ? this.workspace : this.workspace.projection) as any;
        const page = p.endsWith("/workspace") ? body.projection : body;
        const cursor = url.searchParams.get("cursor");
        const tailward = !cursor || url.searchParams.get("anchor") === "tail";
        if (p.endsWith("/projection") && cursor) {
          const current = this.currentCursor(cursor);
          if (current === null) {
            await sleep(this.fetchMs);
            return route.fulfill({ status: 409, contentType: "application/json", body: JSON.stringify({ detail: { code: "stale_generation", message: "The render generation changed; restart pagination from the current generation." } }) });
          }
          const at = page.items.findIndex((item: Item) => (item.event as any)?.cursor === current);
          page.items = tailward ? (at < 0 ? [] : page.items.slice(0, at)) : page.items.slice(at + 1);
        }
        if (this.tape.pageSize && tailward && page.items.length > this.tape.pageSize) {
          // The newest pageSize rows before the cursor; the cursor for the page above is its first row.
          page.items = page.items.slice(-this.tape.pageSize);
          page.has_more = true;
          page.next_cursor = (page.items[0].event as any)?.cursor ?? null;
        } else if (this.tape.pageSize && !tailward && page.items.length > this.tape.pageSize) {
          // A forward read stops after pageSize rows too; the cursor for the rest is its last row.
          page.items = page.items.slice(0, this.tape.pageSize);
          page.has_more = true;
          page.next_cursor = (page.items[page.items.length - 1].event as any)?.cursor ?? null;
        }
        await sleep(this.fetchMs);
        return json(route, body);
      }
      if (p === `${base}/turns`) return json(route, this.fixture.turns);
      if (p === `${base}/subagents`) return json(route, { found: true, session_id: this.sessionId, children: this.subagents, child_references: [] });
      if (p.endsWith("/lock")) return json(route, { locked: false });
      if (p.endsWith("/input") && route.request().method() === "POST") {
        const body = JSON.parse(route.request().postData() ?? "{}");
        this.requestId = body.client_request_id;
        this.receipt = { id: null, live_input_id: "live-1", client_request_id: body.client_request_id, durable_event_id: null, origin: "user", text: body.text, intent: this.tape.steers ? "steer" : "auto", status: "delivered", disposition: "accepted", delivery_status: "delivered", ...(this.tape.steers ? { delivery: "waiting_for_agent" } : {}), last_error: null, created_at: new Date().toISOString(), attachments: [], turn: null };
        if (this.tape.steers) {
          this.workspace.projection.items.push({ kind: "input", session_id: this.sessionId, timestamp: this.receipt.created_at, placement: "tail", input: this.receipt });
          setTimeout(() => void this.emit("workspace_changed", { change_kind: "console_turn", inputs_moved: true, latest_event_id: this.seq++ }).catch(() => {}), this.fetchMs);
        }
        return json(route, { disposition: "accepted", outcome: "sent", input_id: null, live_input_id: "live-1", client_request_id: body.client_request_id, intent: this.receipt.intent, turn: null, queued: [this.receipt] });
      }
      if (p.endsWith("/inputs")) return json(route, this.receipt ? [this.receipt] : []);
      if (p === "/api/timeline/sessions") return json(route, buildRailSessionsFixture(this.fixture.session));
      if (p === "/api/auth/status") return json(route, { authenticated: true, user: { id: 1, email: "qa@longhouse.ai", display_name: "QA", role: "admin" } });
      if (p === "/api/auth/methods") return json(route, { google: false, password: false, sso: false, sso_url: null });
      if (p === "/api/auth/me") return json(route, { id: 1, email: "qa@longhouse.ai", name: "QA", role: "admin" });
      return json(route, {});
    });
    this.page = await this.context.newPage();
    this.page.on("pageerror", (err) => console.error("[pageerror]", err.message));
    await this.page.goto(`${baseUrl}/timeline/${this.sessionId}`, { waitUntil: "load", timeout: 90_000 });
    if (this.workspace.projection.items.length > 0) {
      await this.page.locator('[data-testid="session-timeline-row"]').first().waitFor({ state: "visible", timeout: 30_000 });
    }
    await this.page.locator(".session-chat-composer textarea").waitFor({ state: "visible", timeout: 15_000 });
    await sleep(600);
    if (this.tape.pageSize) {
      // The reader has been up through the history, so the page holds older pages above the tail, then came back down.
      const scroll = (top: boolean) => this.page.evaluate((up) => {
        const list = document.querySelector(".timeline-pane__list");
        if (list) list.scrollTop = up ? 0 : list.scrollHeight;
      }, top);
      for (let i = 0; i < 6; i++) { await scroll(true); await sleep(250); }
      await scroll(false);
      await sleep(400);
    }
    if (this.tape.reader === "away") {
      await this.page.locator(".timeline-pane__list").hover();
      await this.page.mouse.wheel(0, -900);
      await sleep(400);
    }
  }

  emit(type: string, payload: Record<string, unknown>) {
    return this.page.evaluate(([t, p]) => (window as unknown as Win).__stream.emit(t as string, p), [type, { session_id: this.sessionId, server_now_ms: Date.now(), ...payload }] as const);
  }

  async apply(step: Step) {
    if (step.kind === "draft") {
      await this.page.locator(".session-chat-composer textarea").fill(step.text);
      return;
    }
    if (step.kind === "header") {
      this.workspace.session.sync_warning = step.usage ? { status: "stalled", headline: "Waiting for sync" } : null;
      this.workspace.session.permission_mode = "bypassPermissions";
      this.workspace.session.usage_latest = step.usage ? {
        label: "example-long-model-name · xhigh · 80k ctx", effort: "xhigh",
        context_tokens: 80000, context_window: 1000000, cost_usd: 45.44,
        rate_limits: [{ kind: "weekly", percent_used: 86 }],
      } : null;
      await this.emit("workspace_changed", { change_kind: "runtime", latest_event_id: this.seq++ });
      return;
    }
    if (step.kind === "state_delta") {
      const session = { ...this.workspace.session, usage_latest: null, sync_warning: null, permission_mode: "bypass" };
      await this.emit("state_delta", { state: { session } });
      // Screenshot capture can consume the interval before the next step.
      // Give the film two real frames before the full read clears usage.
      await this.page.evaluate(() => new Promise<void>((resolve) =>
        requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
      return;
    }
    if (step.kind === "activity") {
      this.setActivity(step);
      await this.emit("workspace_changed", { change_kind: "runtime", latest_event_id: this.seq++ });
    } else if (step.kind === "preview") {
      const frame = 900_000 + this.seq++;
      const p = { role: "assistant", event_id: frame, event_origin: "live_provisional", updated_at: new Date().toISOString(), ...step.preview };
      if (p.kind !== "thinking") this.workspace.session.transcript_preview = p;
      await this.emit("workspace_changed", { change_kind: "transcript_preview", latest_event_id: frame, transcript_preview: p });
    } else if (step.kind === "ingest") {
      this.workspace.session.transcript_preview = null;
      if (this.receipt && step.items.some((i) => i.event?.role === "user")) this.receipt = { ...this.receipt, durable_event_id: "evt-user" };
      const base = this.revision;
      const served = step.served !== false ? this.serve(step.items) : [];
      if (this.tape.revisions) {
        // Rows on the wake, as zerg/services/wake_rows.py sends them: they follow the revision before this commit.
        const { items: _held, ...header } = structuredClone(this.workspace.projection);
        const rows = served.length
          ? { ...header, items: served, has_more: false, next_cursor: null, base_revision: base, transcript_revision: this.revision, tool_states: {}, events_added: served.length }
          : null;
        const wake = { change_kind: "ingest", latest_event_id: this.seq++, transcript_preview: null, transcript_revision: this.revision, ...(rows ? { rows } : { rows_skipped: "no_render" }) };
        if (step.wakeDelayMs) {
          setTimeout(() => void this.emit("workspace_changed", wake).catch(() => {}), step.wakeDelayMs);
          return;
        }
        await this.emit("workspace_changed", wake);
        return;
      }
      const tail = this.workspace.projection.items.slice(-PUSH_WINDOW) as Item[];
      await this.emit("workspace_changed", { change_kind: "ingest", latest_event_id: this.seq++, transcript_preview: null, projection_delta: "follows" });
      const snapshot = structuredClone(this.workspace.projection);
      setTimeout(() => {
        void this.emit("projection_delta", { delta: { ...snapshot, anchor_cursor: (tail[0].event as any)?.cursor, items: structuredClone(tail.slice(1)), has_more: false, next_cursor: null } }).catch(() => {});
      }, Math.max(5, Math.floor(this.fetchMs / 2)));
    } else if (step.kind === "workspace_snapshot") {
      this.workspace.session.transcript_preview = null;
      if (step.session_state) {
        this.workspace.session.session_state = withServedSignal(structuredClone(step.session_state) as any);
      }
      if (step.usage_latest !== undefined) {
        this.workspace.session.usage_latest = structuredClone(step.usage_latest);
      }
      if (step.pending_background_agent_count !== undefined) {
        this.workspace.session.pending_background_agent_count = step.pending_background_agent_count;
      }
      if (Array.isArray(step.subagents)) {
        this.subagents = structuredClone(step.subagents);
      }
      if (Array.isArray(step.items)) {
        const nextItems = structuredClone(step.items);
        for (const item of nextItems) this.prepare(item);
        this.workspace.projection.items = nextItems;
        this.workspace.projection.total = nextItems.length;
      }
      this.workspace.projection.transcript_revision = (this.workspace.projection.transcript_revision ?? 1) + 1;
      await this.emit("workspace_changed", { change_kind: "ingest", latest_event_id: this.seq++, transcript_preview: null });
    } else if (step.kind === "send") {
      const box = this.page.locator(".session-chat-composer textarea");
      await box.fill(step.text);
      await box.press("Enter");
    } else if (step.kind === "rewrite") {
      const p = this.workspace.projection;
      p.items = (p.items as Item[]).filter((item) => !item.event || !step.hide.includes(item.event.id));
      p.total = p.items.length;
      this.bumpRevision();
      await this.emit("workspace_changed", { change_kind: "transcript_rewrite", latest_event_id: this.seq++, transcript_revision: this.revision });
    } else if (step.kind === "rebuild") {
      // A host render committed a new generation: same rows, same ids, new cursors, one rewrite wake.
      this.generation += 1;
      if (step.moved) this.movedGenerations.push(this.generation);
      const p = this.workspace.projection;
      p.generation_id = `gen-replay-${this.generation}`;
      for (const item of p.items as Item[]) this.prepare(item);
      this.bumpRevision();
      await this.emit("workspace_changed", { change_kind: "ingest", latest_event_id: this.seq++, ...(this.tape.revisions ? { transcript_revision: this.revision, rows_skipped: "render_rebuild" } : {}) });
    } else if (step.kind === "restart") {
      await this.page.evaluate(() => (window as unknown as Win).__stream.restart("epoch-2"));
    } else if (step.kind === "drop-stream") {
      await this.page.evaluate(() => (window as unknown as Win).__stream.drop());
    } else {
      await this.page.evaluate(() => (window as unknown as Win).__stream.back());
      await this.emit("workspace_changed", { change_kind: "ingest", latest_event_id: this.seq++, replayed: true });
    }
  }

  /** The host's page: a resent row replaces itself, as the projection does. Returns the rows as served. */
  serve(items: Item[]): Item[] {
    const list = this.workspace.projection.items as Item[];
    const served: Item[] = [];
    for (const raw of items) {
      const item = structuredClone(raw);
      const origin = (item.event as any)?.input_origin;
      if (origin?.client_request_id === "@send") origin.client_request_id = this.requestId;
      this.prepare(item);
      const at = list.findIndex((held) => held.event?.id === item.event?.id);
      if (at >= 0) list[at] = item;
      else {
        const before = this.tape.outOfOrder
          ? list.findIndex((held) => held.event && item.event && Date.parse(held.event.timestamp) > Date.parse(item.event.timestamp))
          : -1;
        // A waiting input stays after every row, and its transcript row takes its place.
        if (origin?.client_request_id) {
          const waiting = list.findIndex((held) => held.kind === "input" && held.input?.client_request_id === origin.client_request_id);
          if (waiting >= 0) list.splice(waiting, 1);
        }
        const tail = list.findIndex((held) => held.kind === "input");
        const end = tail < 0 ? list.length : tail;
        list.splice(before < 0 ? end : before, 0, item);
      }
      served.push(structuredClone(item));
    }
    this.workspace.projection.total = list.length;
    this.bumpRevision();
    return served;
  }

  /** A commit that changed served rows raises the revision every later page and wake carries. */
  bumpRevision() {
    if (!this.tape.revisions) return;
    this.revision += 1;
    this.workspace.projection.transcript_revision = this.revision;
  }

  async play(onMoment?: (label: string) => Promise<void>): Promise<Played> {
    const truth: Played["truth"] = [];
    await this.page.evaluate(() => (window as unknown as Win).__film.start());
    this.t0 = Date.now();
    const shift = (_key: string, value: unknown) => {
      if (typeof value !== "string" || !/^(?:2029-12-31|2030-01-01)T/.test(value)) return value;
      return new Date(Date.parse(value) - TAPE_EPOCH + this.t0).toISOString();
    };
    this.tape.steps = JSON.parse(JSON.stringify(this.tape.steps), shift);
    const end = this.tape.steps[this.tape.steps.length - 1].at;
    const marks = [0.15, 0.4, 0.65, 0.9].map((f) => f * end);
    for (const { at, step } of this.tape.steps) {
      const wait = this.t0 + at - Date.now();
      if (wait > 0) await sleep(wait);
      while (onMoment && marks.length && at >= marks[0]) { marks.shift(); await onMoment(`${Math.round((at / end) * 100)}`); }
      truth.push({ t: Date.now() - this.t0, step });
      await this.apply(step);
    }
    await sleep(this.tailSettleMs);
    if (onMoment) await onMoment("end");
    const frames = await this.page.evaluate(() => (window as unknown as Win).__film.stop());
    return { frames, truth };
  }

  async close() { await this.context?.close(); }
}
