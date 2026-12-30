import { describe, expect, it } from "vitest";
import { heldSpace, type TailLayout } from "../heldSpace";

const rows = new Map(["ask", "work", "reply", "saved"].map((name) => [name, document.createElement("div")]));
const at = (tops: Record<string, number>, bottom: number, held = 0): TailLayout => ({
  tops: new Map(Object.entries(tops).map(([name, top]) => [rows.get(name)!, top])),
  bottom,
  held,
});
const view = 3_000;
const pinned = { pinned: true, view };

describe("heldSpace", () => {
  it("holds a reply still when the message under it moves above it", () => {
    // 100 px of message leave the end and go in above the reply.
    expect(heldSpace(at({ ask: 0, reply: 50 }, 250), at({ ask: 0, saved: 50, reply: 150 }, 250), pinned)).toBe(100);
  });

  it("is used up by what arrives below, not by what goes in above", () => {
    const held = at({ ask: 0, reply: 150 }, 250, 100);
    expect(heldSpace(held, at({ ask: 0, reply: 150 }, 290), pinned)).toBe(60);
    expect(heldSpace(held, at({ ask: 0, reply: 150 }, 400), pinned)).toBe(0);
    expect(heldSpace(held, at({ ask: 0, saved: 50, reply: 190 }, 290), pinned)).toBe(100);
    // History loading above moves everything alike.
    expect(heldSpace(held, at({ ask: 500, reply: 650 }, 750), pinned)).toBe(100);
  });

  it("holds for a row that got shorter only what the caller freed", () => {
    const before = at({ ask: 0, work: 50 }, 400);
    const after = at({ ask: 0, work: 50, reply: 100 }, 180);
    expect(heldSpace(before, after, pinned)).toBe(0);
    expect(heldSpace(before, after, { pinned: true, view, freed: 200 })).toBe(200);
    expect(heldSpace(before, after, { pinned: true, view, freed: 900 })).toBe(220);
  });

  it("holds any drop once there is space, as when a sent message's saved row is a little shorter", () => {
    expect(heldSpace(at({ ask: 0, work: 50 }, 400, 60), at({ ask: 0, work: 50 }, 397), pinned)).toBe(63);
  });

  it("holds nothing new for a reader away from the bottom", () => {
    const after = at({ ask: 0, saved: 50, reply: 150 }, 250);
    expect(heldSpace(at({ ask: 0, reply: 50 }, 250), after, { pinned: false, view })).toBe(0);
    expect(heldSpace(at({ ask: 0, reply: 50 }, 250, 30), after, { pinned: false, view })).toBe(30);
  });

  it("holds nothing when no row is left to keep still", () => {
    expect(heldSpace(at({ ask: 0 }, 900, 80), at({ reply: 0 }, 100), pinned)).toBe(0);
  });

  it("holds nothing for a row that moved down past the others", () => {
    // A send the page lost the place of goes from above the turn to the end.
    const before = at({ saved: 0, ask: 400, work: 500, reply: 550 }, 1350);
    const after = at({ ask: 0, work: 100, reply: 150, saved: 950 }, 1350);
    expect(heldSpace(before, after, pinned)).toBe(0);
    // And back: the rows under it are held, by its own height and no more.
    expect(heldSpace(after, before, pinned)).toBe(400);
  });

  it("does not add up when a row keeps changing places", () => {
    const up = { saved: 0, ask: 400, work: 500, reply: 550 };
    const down = { ask: 0, work: 100, reply: 150, saved: 950 };
    let held = 0;
    for (let i = 0; i < 20; i++) {
      const [from, to] = i % 2 ? [down, up] : [up, down];
      held = heldSpace(at(from, 1350, held), at(to, 1350), pinned);
      expect(held).toBeLessThanOrEqual(400);
    }
  });

  it("never takes more than a third of the view", () => {
    expect(heldSpace(at({ ask: 0, reply: 50 }, 2000), at({ ask: 0, saved: 50, reply: 1500 }, 2000), { pinned: true, view: 900 })).toBe(300);
    expect(heldSpace(at({ ask: 0 }, 2000, 200), at({ ask: 0 }, 100), { pinned: true, view: 900 })).toBe(300);
    expect(heldSpace(at({ ask: 0 }, 900, 800), at({ ask: 0 }, 900), { pinned: false, view: 900 })).toBe(300);
  });

  it("leaves out what is already kept empty of its share of the view", () => {
    const before = at({ ask: 0, work: 50 }, 900, 60);
    const after = at({ ask: 0, work: 50 }, 100);
    expect(heldSpace(before, after, { pinned: true, view: 900 })).toBe(300);
    expect(heldSpace(before, after, { pinned: true, view: 900, reserved: 220 })).toBe(80);
    expect(heldSpace(before, after, { pinned: true, view: 900, reserved: 400 })).toBe(0);
  });
});
