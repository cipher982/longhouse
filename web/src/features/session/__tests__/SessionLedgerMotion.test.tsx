import { render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SessionLedger, type SessionLedgerState } from "../SessionLedger";

const working: SessionLedgerState = {
  tone: "working",
  headline: "Running a command",
  detail: null,
  detailKind: "literal",
  observation: "",
  connection: "connected",
  animateWork: true,
  outputAgeSeconds: null,
  heartbeatAgeMs: null,
  receiptMarks: [],
  facts: [],
};

class MockResizeObserver {
  observe = vi.fn();
  disconnect = vi.fn();
}

describe("SessionLedger working glyph", () => {
  beforeEach(() => vi.stubGlobal("ResizeObserver", MockResizeObserver));
  afterEach(() => vi.unstubAllGlobals());

  it("leaves rotation to the shared heartbeat in the app (no inline transform)", () => {
    const { container } = render(<SessionLedger state={working} />);
    const glyph = container.querySelector<HTMLElement>(".session-ledger__glyph");
    expect(glyph).not.toBeNull();
    expect(container.querySelector(".session-ledger")?.getAttribute("data-work-motion")).toBe("active");
    // An inline transform would beat the :root[data-beat] rules and freeze the arc.
    expect(glyph!.style.transform).toBe("");
  });

  it("rotates from the supplied clock in clocked mode", () => {
    const { container } = render(<SessionLedger state={working} motionTimeMs={1_800} />);
    const glyph = container.querySelector<HTMLElement>(".session-ledger__glyph");
    expect(glyph!.style.transform).toBe("rotate(90deg)");
  });
});
