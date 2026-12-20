/** A phone sends a prompt into each recorded terminal. Phone replies
 * appear on the same frames as their matching text in the recording. */
import claudeFixture from "../../scripts/terminal/fixtures/claude-handoff.json";
import codexFixture from "../../scripts/terminal/fixtures/codex-empty.json";
import opencodeFixture from "../../scripts/terminal/fixtures/opencode-hints.json";
import type { GridTimeline } from "../terminal/TerminalGrid";
import { claudeHandoff, codexTile, opencodeTile } from "./recordings";

/* ── Recording helpers ───────────────────────────────────────────────── */

export interface RecordedTurn {
  prompt: string;
  idleSec: number;
  typedSec: number;
}

interface TurnGridMeta {
  prompt?: string;
  promptIdleSec?: number;
  promptTypedSec?: number;
  turns?: Array<{ prompt: string; idleSec?: number; typedSec?: number }>;
}

/** Every prompt the recorded session received, with compile-time anchors. */
export function recordingTurns(grid: GridTimeline): RecordedTurn[] {
  const meta = grid.meta as TurnGridMeta;
  const raw = meta.turns ?? [
    { prompt: meta.prompt ?? "", idleSec: meta.promptIdleSec, typedSec: meta.promptTypedSec },
  ];
  return raw.map((turn) => {
    if (!turn.prompt || turn.idleSec === undefined || turn.typedSec === undefined) {
      throw new Error("recording has no prompt anchors — recompile its grid with compile.ts");
    }
    return { prompt: turn.prompt, idleSec: turn.idleSec, typedSec: turn.typedSec };
  });
}

const squash = (s: string) => s.replace(/\s+/g, "");

function stateText(grid: GridTimeline, index: number): string {
  const state = grid.states[index];
  return squash(state.rows.map((ri) => grid.rowPool[ri].map((run) => run.text).join("")).join(""));
}

/** First recording second at/after `fromSec` whose screen shows `text`. */
export function firstShownSec(grid: GridTimeline, text: string, fromSec: number): number {
  // Terminals wrap long replies, so match a leading slice that fits one row.
  const needle = squash(text).slice(0, 24);
  for (let i = 0; i < grid.states.length; i++) {
    if (grid.states[i].t >= fromSec && stateText(grid, i).includes(needle)) {
      return grid.states[i].t;
    }
  }
  throw new Error(`recording never shows ${JSON.stringify(text)} after ${fromSec}s`);
}

/* ── Fixture transcript → phone items ────────────────────────────────── */

interface FixtureTool {
  name: string;
  input: Record<string, unknown>;
}
interface Fixture {
  turns: Array<{ text?: string; tools?: FixtureTool[] }>;
}

export interface TranscriptItem {
  kind: "message" | "tool";
  text: string;
}

const baseName = (p: unknown) => String(p ?? "").split("/").pop() ?? "";

function toolLabel(tool: FixtureTool): string {
  const input = tool.input;
  switch (tool.name.toLowerCase()) {
    case "read":
      return `Read ${baseName(input.file_path ?? input.filePath)}`;
    case "edit":
      return `Edited ${baseName(input.file_path ?? input.filePath)}`;
    case "bash":
      return `Ran ${String(input.command)}`;
    default:
      return tool.name;
  }
}

/** Assistant replies + tool rows for fixture turns [from, to). */
function transcriptFor(fixture: Fixture, from: number, to: number): TranscriptItem[] {
  const items: TranscriptItem[] = [];
  for (const turn of fixture.turns.slice(from, to)) {
    if (turn.text) items.push({ kind: "message", text: turn.text });
    const labels = (turn.tools ?? []).map(toolLabel);
    const counts = new Map<string, number>();
    for (const label of labels) counts.set(label, (counts.get(label) ?? 0) + 1);
    for (const [label, n] of counts) {
      items.push({ kind: "tool", text: n > 1 ? `${label} ×${n}` : label });
    }
  }
  return items;
}

const lastReply = (fixture: Fixture, before = fixture.turns.length) =>
  [...fixture.turns.slice(0, before)].reverse().find((t) => t.text)?.text ?? "";

const firstReply = (fixture: Fixture) => fixture.turns.find((t) => t.text)?.text ?? "";

/**
 * Open a tile just before its first reply: after the provider's splash,
 * tips, and logo, with the prompt already submitted and work starting.
 */
const WORK_LEAD_SEC = 0.55;
const workStartSec = (grid: GridTimeline, fixture: Fixture) =>
  firstShownSec(grid, firstReply(fixture), recordingTurns(grid)[0].typedSec) - WORK_LEAD_SEC;

/* ── The sessions ────────────────────────────────────────────────────── */

export interface HeroSession {
  id: "claude" | "codex" | "opencode";
  /** ProviderGlyph key. */
  glyph: string;
  name: string;
  accent: string;
  machine: string;
  timeline: GridTimeline;
  title: string;
  preview: string;
  /** Recording seconds replayed during the agents chapter. */
  window: { startSec: number; endSec: number };
}

const CLAUDE_TURNS = recordingTurns(claudeHandoff);
/** claude-handoff.json: turns 0-3 answer prompt 1, turns 4-6 answer prompt 2. */
const CLAUDE_FIRST_REPLY_TURNS = 4;

export const HERO_SESSIONS: HeroSession[] = [
  {
    id: "claude",
    glyph: "claude",
    name: "Claude Code",
    accent: "#E8875A",
    machine: "macbook",
    timeline: claudeHandoff,
    title: CLAUDE_TURNS[0].prompt,
    preview: lastReply(claudeFixture, CLAUDE_FIRST_REPLY_TURNS),
    window: {
      startSec: workStartSec(claudeHandoff, claudeFixture),
      endSec:
        firstShownSec(
          claudeHandoff,
          lastReply(claudeFixture, CLAUDE_FIRST_REPLY_TURNS),
          CLAUDE_TURNS[0].typedSec,
        ) + 0.3,
    },
  },
  {
    id: "codex",
    glyph: "codex",
    name: "Codex",
    accent: "#7BC9A8",
    machine: "devbox",
    timeline: codexTile,
    title: recordingTurns(codexTile)[0].prompt,
    preview: lastReply(codexFixture),
    window: {
      startSec: workStartSec(codexTile, codexFixture),
      endSec: firstShownSec(codexTile, lastReply(codexFixture), 0) + 0.3,
    },
  },
  {
    id: "opencode",
    glyph: "opencode",
    name: "OpenCode",
    accent: "#6FB7E8",
    machine: "homelab",
    timeline: opencodeTile,
    title: recordingTurns(opencodeTile)[0].prompt,
    preview: lastReply(opencodeFixture),
    window: {
      startSec: workStartSec(opencodeTile, opencodeFixture),
      endSec: firstShownSec(opencodeTile, lastReply(opencodeFixture), 0) + 0.3,
    },
  },
];

/* ── The handoff ─────────────────────────────────────────────────────── */

export interface TimedTranscriptItem extends TranscriptItem {
  /** Recording second at which the terminal first shows this item. */
  shownSec: number;
}

const followUp = CLAUDE_TURNS[1];

export const HANDOFF = {
  prompt: followUp.prompt,
  /**
   * Terminal holds here before Send: turn 1 done, composer empty. NOT the
   * follow-up's idle anchor: Claude Code fills an idle composer with a
   * prompt suggestion, and the mock answers that request with the next
   * scripted reply, so the anchor frame shows the future as ghost text.
   */
  holdSec: HERO_SESSIONS[0].window.endSec,
  /** A remote send lands as one paste: replay starts with it on screen. */
  replayStartSec: followUp.typedSec + 0.05,
  replayEndSec: firstShownSec(claudeHandoff, "Worked for", followUp.typedSec) + 0.2,
  /** What the phone already shows: turn 1, mirrored. */
  history: transcriptFor(claudeFixture, 0, CLAUDE_FIRST_REPLY_TURNS),
  /** Turn 2 items, each revealed when the terminal first shows it. */
  reply: transcriptFor(claudeFixture, CLAUDE_FIRST_REPLY_TURNS, claudeFixture.turns.length).map(
    (item, index, all): TimedTranscriptItem => {
      // Tool rows print right after the reply that introduces them.
      const anchor = item.kind === "message" ? item : [...all.slice(0, index)].reverse().find((i) => i.kind === "message");
      const shownSec = firstShownSec(claudeHandoff, anchor?.text ?? item.text, followUp.typedSec);
      return { ...item, shownSec: item.kind === "tool" ? shownSec + 0.2 : shownSec };
    },
  ),
  project: "demo-repo",
} as const;

/* Each chapter has the same beats, even though the PTYs run at different speeds.
 * Hold on the actual posted prompt before the first output scrolls it away. */
export const HERO_TIMING = {
  openSec: 0.48,
  typeSec: 0.72,
  typedSec: 1.54,
  sendSec: 1.77,
  landSec: 2.08,
  playSec: 2.68,
  finishSec: 4.49,
  closeSec: 5.02,
  chapterSec: 5.5,
} as const;

const T = HERO_TIMING;
function chapter(session: HeroSession, index: number) {
  const { id, timeline, machine, name } = session;
  const turn = recordingTurns(timeline).at(-1)!;
  const fixture = id === "opencode" ? opencodeFixture : codexFixture;
  const reply: TimedTranscriptItem[] = id === "claude" ? HANDOFF.reply :
    fixture.turns.flatMap(({ text }) => text ? [{
      kind: "message" as const, text, shownSec: firstShownSec(timeline, text, turn.typedSec),
    }] : []);
  return {
    id,
    session,
    startSec: index * T.chapterSec,
    caption: `${name} on ${machine}`,
    prompt: turn.prompt,
    history: id === "claude" ? HANDOFF.history : [],
    hold: id === "claude" ? HANDOFF.holdSec : turn.idleSec,
    pasted: id === "claude" ? HANDOFF.replayStartSec : turn.typedSec,
    end: id === "claude" ? HANDOFF.replayEndSec : session.window.endSec,
    reply,
  };
}

export const HERO_CHAPTERS = HERO_SESSIONS.map(chapter);
export const HERO_DURATION_SEC = HERO_CHAPTERS.length * T.chapterSec;
export const HERO_POSTER_SEC = T.landSec + 0.2;

export function heroFrame(seconds: number) {
  const t = Math.max(0, seconds) % HERO_DURATION_SEC;
  const index = Math.floor(t / T.chapterSec);
  const active = HERO_CHAPTERS[index];
  const local = t - active.startSec;
  const progress = (a: number, b: number) => Math.max(0, Math.min(1, (local - a) / (b - a)));
  const replaySec = local < T.landSec ? active.hold :
    active.pasted + (active.end - active.pasted) * progress(T.playSec, T.finishSec);
  const reply = local < T.landSec ? [] : active.reply.filter(item => item.shownSec <= replaySec);
  return {
    active, index, replaySec, reply,
    done: reply.length === active.reply.length,
    typedChars: Math.round(active.prompt.length * progress(T.typeSec, T.typedSec)),
    sentAgo: local - T.sendSec,
    list: 1 - progress(T.openSec, T.typeSec) + progress(T.closeSec, T.chapterSec - 0.18),
    pulse: progress(T.sendSec, T.landSec),
    receive: progress(T.sendSec, T.landSec) - progress(T.playSec, T.playSec + 0.46),
  };
}
