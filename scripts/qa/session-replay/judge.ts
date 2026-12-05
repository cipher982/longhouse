/** The rules, frame by frame. They name what a reader would complain about, not how the page is built. */
import type { Frame, Played, RowSample } from "./player";
import type { Tape } from "./tape";

export interface Check { name: string; value: number; budget: number; unit: string; pass: boolean; evidence?: string }

const STALL_MS = 100;
/** How long the work window keeps a thought or update up (WorkWindow.tsx DWELL_MS). */
const UPDATE_DWELL_MS = 1_800;
/** Words only: the page renders markdown, so its marks never match. */
const squash = (s: string) => s.replace(/[^\p{L}\p{N}\s]/gu, "").replace(/\s+/g, " ").trim();
const isMessage = (r: RowSample) => r.kind === "message" || r.kind.startsWith("session-outbox");
const isWaiting = (r: RowSample) => r.kind === "question" || r.kind === "approval";
/** Enough of a row to recognise it under a new node; clocks and counters tick. */
const gist = (r: RowSample) => squash(r.text).replace(/\d+/g, "#").slice(0, 60);

/** `at` strings: the first frame that broke the rule. */
function first(found: Array<{ t: number; what: string }>) {
  return found.length ? `${Math.round(found[0].t)} ms: ${found[0].what}` : undefined;
}

export function judge(tape: Tape, { frames, truth }: Played): Check[] {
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

  // 2. Text the reader has seen stays, once: replies and the sent message.
  // Text the agent writes while it works is an update: the work row's window
  // shows it until the next thought or update replaces it, and the row keeps
  // it. It must be shown; it need not stay on screen.
  const texts = new Map<string, string>();
  truth.forEach(({ step }, i) => {
    if (step.kind === "preview" && step.preview.kind === "reply") {
      const later = truth.slice(i + 1);
      const end = later.findIndex((x) => x.step.kind === "send");
      const workAfter = (end < 0 ? later : later.slice(0, end)).some(
        (x) => x.step.kind === "preview" && (x.step.preview.kind === "tool" || x.step.preview.kind === "thinking"),
      );
      // The window shows each text at least DWELL_MS (WorkWindow.tsx) and the
      // newest waiting one wins: text replaced sooner may never be drawn.
      const next = later.find((x) => x.step.kind === "preview" && x.step.preview.kind === "reply" && squash(x.step.preview.text).slice(0, 40) !== squash(step.preview.text).slice(0, 40));
      const skippable = next !== undefined && next.t - truth[i].t < UPDATE_DWELL_MS + 700;
      texts.set(squash(step.preview.text).slice(0, 40), workAfter ? (skippable ? "skippable" : "update") : "reply");
    }
    if (step.kind === "send") texts.set(squash(step.text).slice(0, 40), "send");
  });
  const gaps: Array<{ t: number; what: string }> = [];
  const doubles: Array<{ t: number; what: string }> = [];
  for (const [needle, kind] of texts) {
    let seen = false;
    for (const f of frames) {
      const n = f.rows.filter((r) => isMessage(r) && squash(r.text).includes(needle)).length;
      if (n > 1) doubles.push({ t: f.t, what: `${kind} "${needle}" shown ${n} times` });
      if (kind === "update" || kind === "skippable") {
        if (n > 0 || f.rows.some((r) => r.kind === "work" && squash(r.text).includes(needle))) seen = true;
        continue;
      }
      if (n > 0) seen = true;
      else if (seen) gaps.push({ t: f.t, what: `${kind} "${needle}" gone` });
    }
    if (!seen && kind !== "skippable") gaps.push({ t: frames[frames.length - 1].t, what: `${kind} "${needle}" never shown` });
  }
  add("frames missing seen text", gaps.length, 0, "frames", first(gaps));
  add("frames with doubled text", doubles.length, 0, "frames", first(doubles));

  // 3. The reader's place. Away: the row under their eyes holds still. Pinned:
  // following may lift the text, and nothing ever pushes it back down.
  let moved = 0;
  let where: string | undefined;
  for (let i = 1; i < frames.length; i++) {
    const prev = new Map(frames[i - 1].rows.map((r) => [r.node, r]));
    for (const r of frames[i].rows) {
      const p = prev.get(r.node);
      if (!p || !history.has(r.node) && tape.reader === "away") continue;
      if (p.top < 0 || p.top > 900) continue;
      const d = tape.reader === "away" ? Math.abs(r.top - p.top) : r.top - p.top;
      if (d > moved) { moved = d; where = `${Math.round(frames[i].t)} ms: "${squash(r.text).slice(0, 50)}"`; }
    }
  }
  add(tape.reader === "away" ? "reader's row moved" : "text pushed down", moved, 1, "px", where);

  // 4. The dock keeps its height.
  const heights = frames.map((f) => f.dock);
  const dock = Math.max(...heights) - Math.min(...heights);
  add("dock height change", dock, tape.dockMayGrow ? 400 : 1, "px", `${Math.min(...heights)} to ${Math.max(...heights)} px`);

  // 5. Work in progress is always named. Work known only from session state
  // reaches the page by a read: at most one a second (BASE_REFRESH_MIN_INTERVAL_MS),
  // the read itself, and a frame, so 1.5 s; and the line before it may hold for
  // another second (LiveLine HOLD_MS), so 2.5 s to say which work.
  // The limits count time the page was drawing: in a frame that took longer than
  // STALL_MS the machine, not the page, set the pace (a loaded host stalls for seconds).
  const drawn: number[] = [];
  frames.forEach((f, i) => drawn.push(i === 0 ? f.t : drawn[i - 1] + Math.min(f.t - frames[i - 1].t, STALL_MS)));
  const drawnSince = (at: number) => {
    const from = frames.findIndex((f) => f.t > at);
    return (i: number) => (from < 0 || i < from ? 0 : drawn[i] - drawn[from] + Math.min(frames[from].t - at, STALL_MS));
  };
  const quiet: Array<{ t: number; what: string }> = [];
  const claims = truth.filter((x) => x.step.kind === "activity" || x.step.kind === "drop-stream" || x.step.kind === "reconnect");
  let offline = false;
  claims.forEach((claim, i) => {
    if (claim.step.kind !== "activity") { offline = claim.step.kind === "drop-stream"; return; }
    if (claim.step.state === "quiescent" || offline) return;
    const until = claims[i + 1]?.t ?? Infinity;
    const since = drawnSince(claim.t);
    frames.forEach((f, n) => { if (since(n) > 1_500 && f.t < until && !f.live) quiet.push({ t: f.t, what: `no live line while working (frame ${Math.round(n > 0 ? f.t - frames[n - 1].t : 0)} ms after one showing "${frames[n - 1]?.live ?? ""}")` }); });
  });
  add("frames working unseen", quiet.length, 0, "frames", first(quiet));

  // ...and says what it is.
  const behind: Array<{ t: number; what: string }> = [];
  claims.forEach((claim, i) => {
    if (claim.step.kind !== "activity" || claim.step.state !== "executing" || !claim.step.headline || claim.step.waiting) return;
    const until = claims[i + 1]?.t ?? Infinity;
    const want = claim.step.headline;
    const since = drawnSince(claim.t);
    frames.forEach((f, n) => { if (since(n) > 2_500 && f.t < until && !f.live.includes(want)) behind.push({ t: f.t, what: `"${f.live}" while "${want}"` }); });
  });
  add("frames naming old work", behind.length, 0, "frames", first(behind));

  // ...and keeps saying what the live stream said: a thought or a running call stays on the line until the next live
  // item or the turn's end, whatever else lands meanwhile (a provider that saves nothing until the turn ends, such as
  // OMP over Cursor, has only these to show).
  const dropped: Array<{ t: number; what: string }> = [];
  const live = truth.filter((x) => x.step.kind === "preview" || (x.step.kind === "activity" && x.step.state === "quiescent"));
  // A frame sent while the stream was down never reached the page, so it is not the page's to show.
  const sentOffline = new Set<Played["truth"][number]>();
  let down = false;
  for (const x of truth) {
    if (x.step.kind === "drop-stream" || x.step.kind === "reconnect") down = x.step.kind === "drop-stream";
    else if (down && x.step.kind === "preview") sentOffline.add(x);
  }
  live.forEach((item, i) => {
    if (item.step.kind !== "preview" || sentOffline.has(item)) return;
    const p = item.step.preview;
    const name = p.kind === "thinking" ? p.text.trim().split("\n").at(-1) : p.kind === "tool" && p.tool_call_state === "running" ? p.tool_intent || p.text : "";
    const want = squash(name ?? "").slice(0, 30);
    if (!want) return;
    const until = live[i + 1]?.t ?? Infinity;
    const since = drawnSince(item.t);
    frames.forEach((f, n) => { if (since(n) > 2_500 && f.t < until && !squash(f.live).includes(want)) dropped.push({ t: f.t, what: `"${f.live}" while the stream said "${want}"` }); });
  });
  add("frames dropping live work", dropped.length, 0, "frames", first(dropped));

  // 6. The page does not pile up: at most one row of work between two messages.
  let pile = 0;
  let pileAt: string | undefined;
  for (const f of frames) {
    let run = 0;
    for (const r of f.rows) {
      if (history.has(r.node) || isWaiting(r)) continue;
      // A notice that arrives on its own started this work, as a message would.
      run = isMessage(r) || r.kind === "provider-notification" ? 0 : run + 1;
      if (run > pile) { pile = run; pileAt = `${Math.round(f.t)} ms`; }
    }
  }
  add("work rows between messages", pile, 1, "rows", pileAt);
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
