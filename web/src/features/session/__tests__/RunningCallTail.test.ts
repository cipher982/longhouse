import { describe, expect, it } from "vitest";
import { liveOutput, type ToolInteraction } from "@/shared/session/model";

const call = (out: string | null) =>
  ({ callEvent: { tool_output_text: out } }) as unknown as ToolInteraction;

describe("liveOutput", () => {
  it("is null with no output, so no empty tail is drawn", () => {
    expect(liveOutput(call(null), 2)).toBeNull();
    expect(liveOutput(call("  \n"), 2)).toBeNull();
  });
  it("keeps the last two non-blank lines", () => {
    const text = Array.from({ length: 30 }, (_, i) => `l${i + 1}`).join("\n") + "\n\n";
    expect(liveOutput(call(text), 2)).toBe("l29\nl30");
  });
});
