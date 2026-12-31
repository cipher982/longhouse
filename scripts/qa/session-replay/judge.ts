/** The rules, frame by frame. They name what a reader would complain about, not how the page is built. */
import type { Frame, Played, RowSample } from "./player";
import type { Tape } from "./tape";
import type { AgentEventId } from "../../../web/src/shared/api/agents";

export interface Check { name: string; value: number; budget: number; unit: string; pass: boolean; evidence?: string }

const STALL_MS = 100;
const RAW_XML_ENTITY_RE = /<\/?task-(?:notification|id|status|summary|result|usage)>|&amp;&amp;|&quot;[^&]*&quot;/;
const LEGACY_DELEGATION_COUNT_RE = /\b\d+\s+(?:subagents?|shells?)\b/i;
/** Words only: the page renders markdown, so its marks never match. */
const squash = (s: string) => s.replace(/[^\p{L}\p{N}\s]/gu, "").replace(/\s+/g, " ").trim();
const isMessage = (r: RowSample) => r.kind === "message" || r.kind.startsWith("session-outbox");
/** The line that closes the transcript: it is there from the start and holds no history. */
const isLine = (r: RowSample) => r.kind === "live-line";
const isWaiting = (r: RowSample) => r.kind === "question" || r.kind === "approval";
/** The empty space between a row and the one over it. */
const gapAbove = (f: Frame, r: RowSample) => {
  const over = f.rows[f.rows.indexOf(r) - 1];
  return over ? r.top - over.top - over.height : 0;
};
/** Enough of a row to recognise it under a new node; clocks and counters tick. */
const gist = (r: RowSample) => squash(r.text).replace(/\d+/g, "#").slice(0, 60);

/** `at` strings: the first frame that broke the rule. */
function first(found: Array<{ t: number; what: string }>) {
  return found.length ? `${Math.round(found[0].t)} ms: ${found[0].what}` : undefined;
}

export function judge(tape: Tape, { frames, truth, reads, fetchMs }: Played): Check[] {
  const out: Check[] = [];
  const add = (name: string, value: number, budget: number, unit: string, evidence?: string) =>
    out.push({ name, value: Math.round(value * 10) / 10, budget, unit, pass: value <= budget, evidence: value <= budget ? undefined : evidence });

  // Rows that were on the page before the turn are history, not the turn.
  const history = new Set(frames[0].rows.map((r) => r.node));

  // 1. Nothing disappears: a row leaves only in a frame where its replacement is drawn.
  const vanished: Array<{ t: number; what: string }> = [];
  for (let i = 1; i < frames.length; i++) {
    const [a, b] = [frames[i - 1], frames[i]];
    const nodes = new Set(b.rows.map((r) => r.node));
    const gone = a.rows.filter((r) => !nodes.has(r.node));
    if (!gone.length) continue;
    const before = new Set(a.rows.map((r) => r.node));
    const fresh = b.rows.filter((r) => !before.has(r.node));
    const gained = b.rows.reduce((n, r) => n + r.count, 0) - a.rows.reduce((n, r) => n + r.count, 0);
    let folds = Math.max(0, gained);
    for (const r of gone) {
      if (fresh.some((f) => gist(f) === gist(r) || squash(f.text).includes(squash(r.text).slice(0, 40)))) continue;
      if (!isMessage(r) && folds > 0) { folds -= 1; continue; }
      vanished.push({ t: b.t, what: `${r.kind} "${squash(r.text).slice(0, 60)}"` });
    }
  }
  add("rows that disappeared", vanished.length, 0, "rows", first(vanished));

  // 1b. A rebuild keeps every row's id: no row the reader holds is drawn again under a new node, and none is drawn twice.
  if (truth.some(({ step }) => step.kind === "rebuild")) {
    const redrawn: Array<{ t: number; what: string }> = [];
    const twice: Array<{ t: number; what: string }> = [];
    for (let i = 1; i < frames.length; i++) {
      const nodes = new Set(frames[i].rows.map((r) => r.node));
      for (const r of frames[i - 1].rows) {
        if (!history.has(r.node) || nodes.has(r.node)) continue;
        if (frames[i].rows.some((f) => !history.has(f.node) && gist(f) === gist(r))) redrawn.push({ t: frames[i].t, what: `${r.kind} "${squash(r.text).slice(0, 60)}"` });
      }
    }
    for (const f of frames) {
      const seen = new Set<string>();
      for (const r of f.rows) {
        if (!isMessage(r)) continue;
        const text = squash(r.text).slice(0, 120);
        if (text && seen.has(text)) twice.push({ t: f.t, what: `${r.kind} "${text.slice(0, 60)}"` });
        seen.add(text);
      }
    }
    add("held rows redrawn", redrawn.length, 0, "rows", first(redrawn));
    add("frames with a row drawn twice", twice.length, 0, "frames", first(twice));
  }

  // 2. Text the reader has seen stays, once: replies and the sent message.
  const texts = new Map<string, string>();
  for (const { step } of truth) {
    if (step.kind === "preview" && step.preview.kind === "reply") texts.set(squash(step.preview.text).slice(0, 40), "reply");
    if (step.kind === "send") texts.set(squash(step.text).slice(0, 40), "send");
  }
  const gaps: Array<{ t: number; what: string }> = [];
  const doubles: Array<{ t: number; what: string }> = [];
  for (const [needle, kind] of texts) {
    let seen = false;
    for (const f of frames) {
      const n = f.rows.filter((r) => isMessage(r) && squash(r.text).includes(needle)).length;
      if (n > 1) doubles.push({ t: f.t, what: `${kind} "${needle}" shown ${n} times` });
      if (n > 0) seen = true;
      else if (seen) gaps.push({ t: f.t, what: `${kind} "${needle}" gone` });
    }
    if (!seen) gaps.push({ t: frames[frames.length - 1].t, what: `${kind} "${needle}" never shown` });
  }
  // 2b. A steer stands where the agent read it: no work is drawn below it before then, and it locks there.
  if (tape.steers && tape.sends) {
    const jumps: Array<{ t: number; what: string }> = [];
    const isSteer = (r: RowSample) => isMessage(r) && r.text.includes(tape.sends!);
    let above: Set<string | number> | null = null;
    for (const f of frames) {
      const at = f.rows.findIndex(isSteer);
      if (at < 0) continue;
      const below = f.rows.slice(at + 1).filter((r) => !r.send && !isLine(r));
      if (f.rows[at].send) {
        above = new Set(f.rows.slice(0, at).map((r) => r.node));
        if (below.length) jumps.push({ t: f.t, what: `${below[0].kind} "${squash(below[0].text).slice(0, 60)}" below a steer the agent has not read` });
      } else {
        const moved = below.find((r) => above?.has(r.node));
        if (moved) jumps.push({ t: f.t, what: `${moved.kind} "${squash(moved.text).slice(0, 60)}" went below the steer once it was read` });
      }
    }
    if (above === null) jumps.push({ t: 0, what: "the steer was never drawn waiting" });
    add("frames with the steer out of place", jumps.length, 0, "frames", first(jumps));
  }
  add("frames missing seen text", gaps.length, 0, "frames", first(gaps));
  add("frames with doubled text", doubles.length, 0, "frames", first(doubles));

  // The runtime sends a null usage placeholder between complete reads.
  for (const [i, event] of truth.entries()) {
    if (event.step.kind !== "state_delta") continue;
    const during = frames.filter((f) => f.t >= event.t && f.t < truth[i + 1]?.t);
    const heights = frames.map((f) => f.headerHeight ?? 0);
    add("header height change", Math.max(...heights) - Math.min(...heights), 0, "px");
    add("sync warning missing during update", during.some((f) => !f.syncWarning) ? 1 : 0, 0, "updates");
    const held = during.length > 0 && during.every((f) => f.usage === "8% of 1.0M");
    add("usage lost during state update", held ? 0 : 1, 0, "updates");
    add("usage retained after full clear", frames.at(-1)?.usage ? 1 : 0, 0, "updates");
  }

  // 3. The reader's place. Away: the row under their eyes holds still. Pinned:
  // following may lift the text, and nothing ever pushes it back down.
  let moved = 0;
  let where: string | undefined;
  for (let i = 1; i < frames.length; i++) {
    const prev = new Map(frames[i - 1].rows.map((r) => [r.node, r]));
    for (const r of frames[i].rows) {
      const p = prev.get(r.node);
      if (!p || !history.has(r.node) && tape.reader === "away") continue;
      // A steer waits under the line; once read it stands above, and the line takes the end again.
      if (tape.sends && isLine(r)) continue;
      if (p.top < 0 || p.top > 900) continue;
      // The line steps down for a row drawn in its place, when the agents listed under it give the room.
      // The space over it is unchanged, or the row there is new (with its own margin) and the line's
      // bottom edge held: a loaded machine paints a work row growing and the reply after it as one frame.
      if (isLine(r) && tape.reader !== "away") {
        const over = frames[i].rows[frames[i].rows.indexOf(r) - 1];
        const gaveRoom = over && !prev.has(over.node) && r.top + r.height <= p.top + p.height + 1;
        if (gaveRoom || gapAbove(frames[i], r) <= gapAbove(frames[i - 1], p) + 1) continue;
      }
      const d = tape.reader === "away" ? Math.abs(r.top - p.top) : r.top - p.top;
      if (d > moved) { moved = d; where = `${Math.round(frames[i].t)} ms: "${squash(r.text).slice(0, 50)}"`; }
    }
  }
  if (!tape.rowsMove) add(tape.reader === "away" ? "reader's row moved" : "text pushed down", moved, 1, "px", where);

  // 3b. Space held above the live line (heldSpace.ts) leaves most of the view to the transcript.
  let blank = 0;
  let blankAt: string | undefined;
  for (const f of frames) {
    const at = f.rows.findIndex(isLine);
    if (at < 1) continue;
    const gap = f.rows[at].top - f.rows[at - 1].top - f.rows[at - 1].height;
    if (gap > blank) { blank = gap; blankAt = `${Math.round(f.t)} ms`; }
  }
  add("blank above the live line", blank, (tape.viewport?.height ?? 900) / 3 + 20, "px", blankAt);

  // 4. The dock keeps its height.
  const heights = frames.map((f) => f.dock);
  const dock = Math.max(...heights) - Math.min(...heights);
  add("dock height change", dock, tape.dockMayGrow ? 400 : 1, "px", `${Math.min(...heights)} to ${Math.max(...heights)} px`);

  // 5. Work in progress is always named. Work known only from session state
  // reaches the page by a read: at most one a second (BASE_REFRESH_MIN_INTERVAL_MS),
  // the read itself, and a frame, so 1.5 s.
  // The limits count time the page was drawing: in a frame that took longer than
  // STALL_MS the machine, not the page, set the pace (a loaded host stalls for seconds).
  const drawnSince = (at: number, pageTime = (from: number, to: number) => to - from) => {
    const from = frames.findIndex((f) => f.t > at);
    const since: number[] = [];
    frames.forEach((f, i) => since.push(from < 0 || i < from ? 0 : (i === from ? 0 : since[i - 1]) + Math.min(pageTime(i === from ? at : frames[i - 1].t, f.t), STALL_MS)));
    return (i: number) => since[i];
  };
  // Nor does the page answer for time it spent waiting on a read the host owed it (fetchMs is what the host was told to take).
  const overdue = reads.map((read) => ({ from: read.asked + fetchMs, to: read.answered })).filter((x) => x.to > x.from).sort((a, b) => a.from - b.from);
  const owedByPage = (from: number, to: number) => {
    let owed = to - from;
    let counted = from;
    for (const x of overdue) {
      const start = Math.max(x.from, counted);
      const end = Math.min(x.to, to);
      if (end > start) { owed -= end - start; counted = end; }
    }
    return owed;
  };
  const quiet: Array<{ t: number; what: string }> = [];
  const claims = truth.filter((x) => x.step.kind === "activity" || x.step.kind === "drop-stream" || x.step.kind === "reconnect");
  let offline = false;
  claims.forEach((claim, i) => {
    if (claim.step.kind !== "activity") { offline = claim.step.kind === "drop-stream"; return; }
    if (claim.step.state === "quiescent" || offline) return;
    const until = claims[i + 1]?.t ?? Infinity;
    const since = drawnSince(claim.t, owedByPage);
    frames.forEach((f, n) => { if (!f.live && f.t < until && since(n) > 1_500) quiet.push({ t: f.t, what: `no live line while working (frame ${Math.round(n > 0 ? f.t - frames[n - 1].t : 0)} ms after one showing "${frames[n - 1]?.live ?? ""}")` }); });
  });
  add("frames working unseen", quiet.length, 0, "frames", first(quiet));

  // ...on a line that never changes height, so no step moves the page.
  const lines = frames.flatMap((f) => (f.lineHeight ? [f.lineHeight] : []));
  add("live line height change", lines.length ? Math.max(...lines) - Math.min(...lines) : 0, 0.5, "px");

  // The composer's strip has the turn, not the step: it never repeats a call, its headline or a thought.
  const leaked: Array<{ t: number; what: string }> = [];
  const workTexts = truth.flatMap(({ step }) =>
    step.kind === "activity" && step.state === "executing" && !step.agents?.length ? [step.headline]
      : step.kind === "preview" && step.preview.kind !== "reply" ? [step.preview.tool_intent || step.preview.text]
      : []).map((text) => squash(text ?? "").slice(0, 30)).filter((text) => text.length > 3);
  for (const f of frames) {
    const said = squash(f.composerHead ?? "");
    const text = workTexts.find((work) => said.includes(work));
    if (text) leaked.push({ t: f.t, what: `the composer says "${f.composerHead}", which repeats "${text}"` });
  }
  add("frames naming work in the composer", leaked.length, 0, "frames", first(leaked));

  // A live item reaches the transcript within 2.5 s of drawing time and stays
  // until the next one or the turn's end.
  const live = truth.filter((x) => x.step.kind === "preview" || (x.step.kind === "activity" && x.step.state === "quiescent"));
  // A frame sent while the stream was down never reached the page, so it is not the page's to show.
  const sentOffline = new Set<Played["truth"][number]>();
  let down = false;
  for (const x of truth) {
    if (x.step.kind === "drop-stream" || x.step.kind === "reconnect") down = x.step.kind === "drop-stream";
    else if (down && x.step.kind === "preview") sentOffline.add(x);
  }
  const unshown: Array<{ t: number; what: string }> = [];
  live.forEach((item, i) => {
    if (item.step.kind !== "preview" || sentOffline.has(item)) return;
    const p = item.step.preview;
    const name = p.kind === "thinking" ? p.text.trim().split("\n").at(-1)
      : p.kind === "tool" && p.tool_call_state === "running" ? p.tool_intent || p.text : "";
    const want = squash(name ?? "").slice(0, 30);
    if (!want) return;
    const until = live[i + 1]?.t ?? Infinity;
    const since = drawnSince(item.t);
    frames.forEach((f, n) => {
      if (since(n) <= 2_500 || f.t >= until) return;
      if (!f.rows.some((r) => (isLine(r) || !history.has(r.node)) && squash(r.text).includes(want))) {
        unshown.push({ t: f.t, what: `no row says "${want}"` });
      }
    });
  });
  add("frames with live work missing from the transcript", unshown.length, 0, "frames", first(unshown));

  // 5b. A message the host served is drawn promptly: within 1.5 s of drawing time after its commit (a wait for a
  // missing revision, a read and a frame), never parked until a later commit or the once-a-minute full read.
  const late: Array<{ t: number; what: string }> = [];
  for (const x of truth) {
    if (x.step.kind !== "ingest" || x.step.served === false) continue;
    for (const item of x.step.items) {
      const event = item.event;
      if (!event || event.role !== "assistant" || event.tool_name || !event.content_text?.trim()) continue;
      const want = squash(event.content_text).slice(0, 40);
      const since = drawnSince(x.t);
      const at = frames.findIndex((f) => f.t >= x.t && f.rows.some((r) => squash(r.text).includes(want)));
      if (at < 0) late.push({ t: frames[frames.length - 1].t, what: `"${want}" never drawn` });
      else if (since(at) > 1_500) late.push({ t: frames[at].t, what: `"${want}" drawn ${Math.round(since(at))} ms after its commit` });
    }
  }
  add("served messages drawn late", late.length, 0, "rows", first(late));

  // 6. The page does not pile up: at most one row of work between two messages.
  let pile = 0;
  let pileAt: string | undefined;
  for (const f of frames) {
    let run = 0;
    for (const r of f.rows) {
      if (history.has(r.node) || isWaiting(r) || isLine(r)) continue;
      // A notice that arrives on its own started this work, as a message would.
      run = isMessage(r) || r.kind === "provider-notification" ? 0 : run + 1;
      if (run > pile) { pile = run; pileAt = `${Math.round(f.t)} ms`; }
    }
  }
  add("work rows between messages", pile, 1, "rows", pileAt);

  // 6b. A call the host served as finished does not keep its spinner, wherever its row sits: at the end of the
  // tape the page shows no more calls running than the host's rows say still run.
  const state = new Map<AgentEventId, boolean>();
  for (const { step } of truth) {
    if (step.kind !== "ingest" || step.served === false) continue;
    for (const item of step.items) {
      const event = item.event;
      if (event?.tool_name && event.role === "assistant") state.set(event.id, event.tool_call_state === "running");
    }
  }
  const stillRunning = [...state.values()].filter(Boolean).length;
  const last = frames[frames.length - 1];
  const spinning = Math.max(0, (last.running ?? 0) - stillRunning);
  add("finished calls still running", spinning, 0, "rows", `${Math.round(last.t)} ms: ${last.running} shown running, ${stillRunning} still running on the host ${(last.pending ?? []).join(", ")}`);

  // 7. Fidelity DOM invariants: no leaked task-notification XML markup in provider notification
  // rows, no legacy delegation count nouns ("N subagents"/"N shells") in the composer header,
  // and no pending turn-end rows rendered with a non-pending tone.
  const rawXml: Array<{ t: number; what: string }> = [];
  const legacyNouns: Array<{ t: number; what: string }> = [];
  const badTurnEnds: Array<{ t: number; what: string }> = [];
  for (const f of frames) {
    for (const r of f.rows) {
      if (r.kind === "provider-notification" && RAW_XML_ENTITY_RE.test(r.text)) {
        rawXml.push({ t: f.t, what: `${r.kind} "${r.text.slice(0, 80)}"` });
      }
    }
    if (f.composerHead && LEGACY_DELEGATION_COUNT_RE.test(f.composerHead)) {
      legacyNouns.push({ t: f.t, what: `composer head "${f.composerHead.slice(0, 80)}"` });
    }
    for (const te of f.turnEnds ?? []) {
      if (/\b(?:still running|pending)\b/i.test(te.text) && te.tone !== "pending") {
        badTurnEnds.push({ t: f.t, what: `turn-end tone=${te.tone} "${te.text.slice(0, 80)}"` });
      }
    }
  }
  add("raw XML entities in DOM", rawXml.length, 0, "hits", first(rawXml));
  add("legacy delegation nouns in head", legacyNouns.length, 0, "frames", first(legacyNouns));
  add("pending turn-ends with wrong tone", badTurnEnds.length, 0, "rows", first(badTurnEnds));
  return out;
}

export const dump = (frames: Frame[]) => {
  const lines: string[] = [];
  let last = "";
  for (const f of frames) {
    const sig = f.rows.slice(-4).map((r) => `${r.kind}#${r.node} "${squash(r.text).slice(0, 34)}"`).join(" | ") + ` || live "${f.live.slice(0, 50)}"`;
    const key = sig.replace(/\d+:\d+|\d+s/g, "");
    if (key !== last) lines.push(`${String(Math.round(f.t)).padStart(6)} ms  dock ${Math.round(f.dock)}  ${sig}`);
    last = key;
  }
  return lines.join("\n");
};
