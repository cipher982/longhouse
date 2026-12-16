import { afterAll, expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { buildLandingTimelineFixture } from "../../scripts/ui-fixtures/landingShowcase";
import { readSession, screen, webStage } from "./session";
import { claudeHandoff } from "../src/demo/recordings";
import { HANDOFF } from "../src/demo/story";
import { flightFrames, promptCell, transferAt, transfers, type Transfer } from "../src/portfolio/transfer";

const dir = mkdtempSync(join(tmpdir(), "portfolio-test-"));
afterAll(() => rmSync(dir, { recursive: true, force: true }));
function log(rows: object[]) {
  const file = join(dir, "rollout.jsonl");
  writeFileSync(file, rows.map((row) => JSON.stringify(row)).join("\n"));
  return file;
}

test("Claude replay excludes side conversations, tool output and hidden text", () => {
  const session = readSession(
    log([
      { type: "user", message: { role: "user", content: "Which test?" } },
      { type: "user", message: { role: "user", content: [{ type: "tool_result", content: "ignore" }] } },
      {
        type: "assistant",
        message: {
          role: "assistant",
          content: [
            { type: "thinking", thinking: "ignore" },
            { type: "text", text: "A failing test." },
          ],
        },
      },
      { type: "assistant", isSidechain: true, message: { role: "assistant", content: "ignore" } },
      { type: "user", message: { role: "user", content: "unanswered" } },
    ]),
  );
  expect(session.messages.map((m) => m.text)).toEqual(["Which test?", "A failing test."]);
  expect(screen(session).workspace.projection.items.map((i) => i.event?.content_text)).toEqual([
    "Which test?",
    "A failing test.",
  ]);
  expect(screen(session, true).projection.items).toHaveLength(1);
  expect(screen().projection.items.some((i) => i.event?.content_text === "Which test?")).toBe(false);
});

test("Codex replay only reads user and assistant text from response items", () => {
  const row = (role: string, type: string, text: string) => ({
    type: "response_item",
    payload: { type: "message", role, content: [{ type, text }] },
  });
  const session = readSession(
    log([
      row("developer", "input_text", "ignore"),
      row("user", "input_text", "Where?"),
      row("assistant", "output_text", "Here."),
      { type: "event_msg", payload: { type: "agent_message", message: "ignore" } },
    ]),
  );
  expect(session.provider).toBe("codex");
  expect(session.messages.map((m) => m.text)).toEqual(["Where?", "Here."]);
});

test("Longhouse exports use the last answered turn and limit excerpts", () => {
  const file = join(dir, "session.json");
  writeFileSync(
    file,
    JSON.stringify({
      metadata: { provider: "claude" },
      events: [
        { role: "user", contentText: "first" },
        { role: "assistant", contentText: "earlier" },
        { role: "user", contentText: "last" },
        { role: "assistant", contentText: "x".repeat(500) },
      ],
    }),
  );
  const result = screen(readSession(file)).projection.items;
  expect(result[0].event?.content_text).toBe("last");
  expect(result[1].event?.content_text?.endsWith("…")).toBe(true);
});

test("the opening timeline does not give away the second turn", () => {
  const before = JSON.stringify(buildLandingTimelineFixture("", true).sessions);
  expect(before).toContain("Fix the inventory count");
  expect(before).not.toMatch(/empty.shelf|four inventory tests/i);
  expect(JSON.stringify(buildLandingTimelineFixture().sessions)).toMatch(/empty.shelf/);
});

test("missing or malformed real input never switches to demo content", () => {
  expect(() => readSession(log([]))).toThrow();
  expect(() => readSession(log([{ type: "assistant", message: { role: "assistant", content: "missing user" } }]))).toThrow();
  expect(() => readSession(join(dir, "missing.json"))).toThrow();
});

test("the web send uses the same words as the Mac without previewing the answer", () => {
  const before = webStage("compose");
  const sent = webStage("sent");
  const reply = webStage("reply");
  expect(JSON.stringify(before)).not.toMatch(/empty.shelf|four inventory tests/i);
  expect(sent.workspace.projection.items.at(-1)?.event?.content_text).toBe(HANDOFF.prompt);
  expect(JSON.stringify(sent)).not.toContain("four inventory tests");
  expect(reply.projection.items.at(-1)?.event?.content_text).toContain("four inventory tests pass");
});

for (const id of Object.keys(transfers) as Transfer[]) {
  test(id + " lands on the first frame with the recorded prompt", () => {
    const arrival = transfers[id].send + flightFrames;
    const { row, column, end } = promptCell();
    for (const offset of [-1, 0, 1]) {
      const { time, landed } = transferAt(id, arrival + offset);
      expect(landed).toBe(offset);
      const state = claudeHandoff.states.filter((s) => s.t <= time).at(-1)!;
      const lines = state.rows.map((r) => claudeHandoff.rowPool[r].map((run) => run.text).join(""));
      if (offset < 0) expect(lines.join("")).not.toContain("empty shelf");
      else expect(lines[row].slice(column, end)).toBe(HANDOFF.prompt);
    }
  });
}
