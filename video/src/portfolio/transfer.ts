import { claudeHandoff } from "../demo/recordings";
import { HANDOFF } from "../demo/story";
import { fps } from "./edits";

// Frames on each film's timeline. Leave time to read the paste before
// Claude Code submits it and scrolls the input line out of view.
const wide = { send: 3 * fps, read: 34, run: 66 };
export const transfers = {
  Relay: wide,
  WebRelay: wide,
  Desk: { send: 10 * fps, read: 30, run: 54 },
  Signal: { send: 5 * fps, read: 17, run: 32 },
  Walkthrough: { send: 20 * fps, read: 42, run: 120 },
};
export type Transfer = keyof typeof transfers;
export const flightFrames = fps;

export function transferAt(id: Transfer, frame: number) {
  const { send, read, run } = transfers[id];
  const elapsed = frame - send;
  const landed = elapsed - flightFrames;
  const progress = Math.max(0, Math.min((landed - read) / run, 1));
  const time =
    landed < 0 ? HANDOFF.holdSec : HANDOFF.replayStartSec + progress * (HANDOFF.replayEndSec - HANDOFF.replayStartSec);
  return { elapsed, landed, time, result: landed >= read + run + 6 };
}

// Resolve the actual row and columns in the recorded frame. Refuse a new
// take that can't show the entire follow-up on the landing frame.
export function promptCell() {
  const state = claudeHandoff.states.filter((s) => s.t <= HANDOFF.replayStartSec).at(-1)!;
  for (const [row, index] of state.rows.entries()) {
    const text = claudeHandoff.rowPool[index].map((run) => run.text).join("");
    const column = text.indexOf(HANDOFF.prompt);
    if (column >= 0) return { row, column, end: column + HANDOFF.prompt.length };
  }
  throw Error("No complete follow-up on the terminal landing frame");
}
