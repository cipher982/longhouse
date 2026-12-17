import { describe, expect, it } from "vitest";
import {
  classifyOwnerText,
  describeCommandReceipt,
  evaluateComposerSlash,
  formatGoalDuration,
  goalEndActionForProvider,
  stripGoalEndMarkers,
} from "../slashCommands";

describe("classifyOwnerText", () => {
  it("matches engine slash_input rules", () => {
    expect(classifyOwnerText("hello")).toEqual({ kind: "text" });
    expect(classifyOwnerText("/tmp/foo.txt is broken")).toEqual({ kind: "text" });
    expect(classifyOwnerText("/")).toEqual({ kind: "text" });
    expect(classifyOwnerText("//goal ship it")).toEqual({
      kind: "literal",
      literal: "/goal ship it",
      leading: "",
    });
    expect(classifyOwnerText("  /goal convert to Rust")).toEqual({
      kind: "command",
      name: "goal",
      token: "/goal",
      leading: "  ",
      args: "convert to Rust",
      rest: " convert to Rust",
    });
    expect(classifyOwnerText("/skill:review")).toMatchObject({
      kind: "command",
      name: "skill:review",
      token: "/skill:review",
      args: "",
    });
  });
});

describe("evaluateComposerSlash", () => {
  it("shows a quiet hint for a valid command and a red refusal for a bare picker", () => {
    const ok = evaluateComposerSlash({
      provider: "antigravity",
      mode: "helm",
      text: "/goal convert to Rust",
      attachmentCount: 0,
    });
    expect(ok).toMatchObject({
      kind: "command",
      token: "/goal",
      refused: false,
    });
    expect(ok?.message).toContain("Antigravity command");

    const picker = evaluateComposerSlash({
      provider: "antigravity",
      mode: "helm",
      text: "/model",
      attachmentCount: 0,
    });
    expect(picker?.refused).toBe(true);
    expect(picker?.message).toContain("opens a picker");

    const pickerWithArg = evaluateComposerSlash({
      provider: "antigravity",
      mode: "helm",
      text: "/model gemini-4-neon",
      attachmentCount: 0,
    });
    expect(pickerWithArg?.refused).toBe(false);
  });

  it("refuses commands with attachments or in a refusing mode", () => {
    const withImage = evaluateComposerSlash({
      provider: "claude",
      mode: "helm",
      text: "/goal finish",
      attachmentCount: 1,
    });
    expect(withImage?.refused).toBe(true);
    expect(withImage?.message).toContain("attachments");

    const cursorConsole = evaluateComposerSlash({
      provider: "cursor",
      mode: "console",
      text: "/goal finish",
      attachmentCount: 0,
    });
    expect(cursorConsole?.refused).toBe(true);
    expect(cursorConsole?.message).toContain("headless");
  });

  it("refuses //cmd literals on providers that read leading slashes", () => {
    const agyLiteral = evaluateComposerSlash({
      provider: "antigravity",
      mode: "helm",
      text: "//goal talk about it",
      attachmentCount: 0,
    });
    expect(agyLiteral?.refused).toBe(true);

    const claudeLiteral = evaluateComposerSlash({
      provider: "claude",
      mode: "helm",
      text: "//goal talk about it",
      attachmentCount: 0,
    });
    expect(claudeLiteral?.refused).toBe(false);
  });
});

describe("describeCommandReceipt", () => {
  it("settles a delivered command whose reply went to the queue, not this page", () => {
    const drained = describeCommandReceipt({
      text: "/goal clear",
      provider: "codex",
      sendState: "delivered",
    });
    expect(drained?.label).toBe("✓ Sent /goal to Codex");
    expect(drained?.dot).toBe(false);
    expect(drained?.tone).toBe("ok");

    const replied = describeCommandReceipt({
      text: "/goal clear",
      provider: "codex",
      sendState: "delivered",
      sendCommandReply: { name: "goal", ran: true, turn_started: false },
    });
    expect(replied?.label).toBe("✓ Codex ran /goal");
  });

  it("moves through sending, delivered-waiting, confirmed, no-confirm, and unrecognized states", () => {
    const sending = describeCommandReceipt({
      text: "/goal ship it",
      provider: "antigravity",
      sendState: "sending",
    });
    expect(sending?.label).toBe("Sending /goal");
    expect(sending?.spinner).toBe(true);

    const waiting = describeCommandReceipt({
      text: "/goal ship it",
      provider: "antigravity",
      sendState: "delivered",
    });
    expect(waiting?.label).toBe("Typed into Antigravity · waiting for it to confirm");
    expect(waiting?.dot).toBe(true);

    const confirmed = describeCommandReceipt({
      text: "/goal ship it",
      provider: "antigravity",
      itemCommand: {
        name: "goal",
        description: "Runs until the goal is complete.",
        recognized: true,
      },
      timestamp: "2026-12-14T15:52:10Z",
    });
    expect(confirmed?.tone).toBe("ok");
    expect(confirmed?.label).toBe("✓ Antigravity ran /goal");
    expect(confirmed?.popover?.description).toBe("Runs until the goal is complete.");
    expect(confirmed?.popover?.source).toContain("Antigravity's session log");

    const typo = describeCommandReceipt({
      text: "/gaol ship it",
      provider: "antigravity",
      itemCommand: { name: "gaol", recognized: false },
    });
    expect(typo?.tone).toBe("warn");
    expect(typo?.label).toBe("⚠ Antigravity read this as text, not a command");

    const cursor = describeCommandReceipt({
      text: "/compact",
      provider: "cursor",
      sendState: "delivered",
    });
    expect(cursor?.label).toBe("Typed into Cursor · Cursor doesn't confirm commands");

    const codexReply = describeCommandReceipt({
      text: "/goal ship it",
      provider: "codex",
      sendState: "delivered",
      sendCommandReply: { name: "goal", ran: true, turn_started: true },
    });
    expect(codexReply?.tone).toBe("ok");
    expect(codexReply?.label).toBe("✓ Codex ran /goal");
  });

  it("leaves plain text and // literals untouched", () => {
    expect(
      describeCommandReceipt({ text: "hello world", provider: "antigravity" }),
    ).toBeNull();
    expect(
      describeCommandReceipt({ text: "//goal literal", provider: "claude" }),
    ).toBeNull();
  });
});

describe("stripGoalEndMarkers", () => {
  it("strips standalone markers while preserving quoted markers inside prose or fences", () => {
    expect(stripGoalEndMarkers("All done.\n\n<!-- GOAL_COMPLETE -->")).toBe("All done.");
    expect(
      stripGoalEndMarkers("Plan: write `<!-- GOAL_COMPLETE -->` when finished.\n```html\n<!-- GOAL_COMPLETE -->\n```"),
    ).toBe("Plan: write `<!-- GOAL_COMPLETE -->` when finished.\n```html\n<!-- GOAL_COMPLETE -->\n```");
  });
});

describe("goal helpers", () => {
  it("formats durations cleanly and picks honest end actions per provider", () => {
    expect(formatGoalDuration(45)).toBe("45s");
    expect(formatGoalDuration(1320)).toBe("22m");
    expect(formatGoalDuration(3 * 3600 + 41 * 60)).toBe("3h 41m");
    expect(goalEndActionForProvider("codex").text).toBe("/goal clear");
    expect(goalEndActionForProvider("antigravity").kind).toBe("message");
  });
});
