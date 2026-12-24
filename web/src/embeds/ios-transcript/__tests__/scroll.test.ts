import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { captureAnchor, resetScrollForTesting, setStickToBottom, settle } from "../scroll";

// jsdom has no layout: one row at `docY` in the document, in a page that scrolls to
// whole points as WebKit does.
let docY = 0;
let scrollY = 0;

beforeEach(() => {
  document.body.innerHTML = '<main id="root"><div></div></main>';
  resetScrollForTesting();
  const row = document.querySelector("#root > div")!;
  row.getBoundingClientRect = () => ({ top: docY - scrollY, bottom: docY - scrollY + 400, height: 400 }) as DOMRect;
  row.getClientRects = () => [row.getBoundingClientRect()] as unknown as DOMRectList;
  vi.spyOn(window, "scrollY", "get").mockImplementation(() => scrollY);
  vi.spyOn(window, "scrollTo").mockImplementation(((_: number, y: number) => {
    scrollY = Math.floor(y);
  }) as typeof window.scrollTo);
});

afterEach(() => {
  vi.restoreAllMocks();
});

it("does not walk the reader's row away over many fractional corrections", () => {
  docY = 1000.7;
  scrollY = 800;
  setStickToBottom(false);
  const before = docY - scrollY;
  for (let update = 0; update < 20; update += 1) {
    docY += 300.9;
    settle("render");
    expect(Math.abs(docY - scrollY - before)).toBeLessThanOrEqual(0.51);
  }
});

it("forgets the fraction once the reader scrolls", () => {
  docY = 1000;
  scrollY = 800;
  setStickToBottom(false);
  docY += 10.4;
  settle("render");
  scrollY = 700;
  captureAnchor();
  const before = docY - scrollY;
  docY += 50;
  settle("render");
  expect(docY - scrollY).toBeCloseTo(before);
});
