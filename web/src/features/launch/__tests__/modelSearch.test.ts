import { describe, expect, it } from "vitest";
import type { MachineModel } from "@/shared/api/index";
import { isUnlistedModel, normalizeModelText, searchModels } from "../modelSearch";

const row = (model: string, label: string, source: MachineModel["source"] = "machine"): MachineModel => ({
  model,
  label,
  source,
  device_id: "cube-ws",
  last_used_at: null,
});

const rows = [
  row("claude-opus-5-5", "Opus 5.5"),
  row("claude-sonnet-5-5", "Sonnet 5.5"),
  row("claude-fable-5-2", "fable 5.2", "history"),
];

describe("normalizeModelText", () => {
  it("reads dots, underscores, slashes and spaces as dashes", () => {
    expect(normalizeModelText(" Claude-Opus-5.5 ")).toBe("claude-opus-5-5");
    expect(normalizeModelText("opus 5.5")).toBe("opus-5-5");
    expect(normalizeModelText("anthropic/claude_opus--5.5")).toBe("anthropic-claude-opus-5-5");
  });
});

describe("searchModels", () => {
  it("returns every row, untouched, for an empty query", () => {
    expect(searchModels(rows, "  ")).toEqual({ matches: rows, didYouMean: null, custom: null });
  });

  it("matches ids and labels in their forgiving form", () => {
    expect(searchModels(rows, "Fable").custom).toBeNull();
    expect(searchModels(rows, "5.5").matches.map((r) => r.model)).toEqual(["claude-opus-5-5", "claude-sonnet-5-5"]);
    expect(searchModels(rows, "Fable").matches.map((r) => r.model)).toEqual(["claude-fable-5-2"]);
  });

  it("offers the listed spelling of a mistyped id without suggesting a second id", () => {
    const result = searchModels(rows, "claude-opus-5.5");
    expect(result.didYouMean?.model).toBe("claude-opus-5-5");
    expect(result.matches).not.toContain(result.didYouMean);
    expect(result.custom).toBeNull();
  });

  it("has no custom choice when the query is a listed id", () => {
    const result = searchModels(rows, "CLAUDE-OPUS-5-5");
    expect(result.custom).toBeNull();
    expect(result.didYouMean).toBeNull();
    expect(result.matches.map((r) => r.model)).toEqual(["claude-opus-5-5"]);
  });

  it("offers an unknown id as custom with nothing else", () => {
    expect(searchModels(rows, "gpt-7")).toEqual({ matches: [], didYouMean: null, custom: "gpt-7" });
  });
});

describe("isUnlistedModel", () => {
  it("flags only a set model that no row carries", () => {
    expect(isUnlistedModel(rows, "")).toBe(false);
    expect(isUnlistedModel(rows, "Claude-Opus-5-5")).toBe(false);
    expect(isUnlistedModel(rows, "claude-opus-5.5")).toBe(true);
  });
});
