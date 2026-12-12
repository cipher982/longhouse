import type { MachineModel } from "@/shared/api/index";

/**
 * Model ids are typed from memory, so the picker compares a forgiving form:
 * lowercase, with `.`, `_`, `/` and spaces read as `-`. "claude-opus-5.5",
 * "Opus 5.5" and "claude-opus-5-5" all meet on the same row.
 */
export function normalizeModelText(text: string | null | undefined): string {
  return (text ?? "")
    .trim()
    .toLowerCase()
    .replace(/[._/\s]+/g, "-")
    .replace(/-+/g, "-")
    .replace(/^-|-$/g, "");
}

export type ModelSearch = {
  /** Rows whose id or label contains the query, in served order. */
  matches: MachineModel[];
  /** A row the query names in another spelling (claude-opus-5.5 for claude-opus-5-5). */
  didYouMean: MachineModel | null;
  /** The query is an id no row has: offer it, with a caution. */
  custom: string | null;
};

function rowMatchesId(row: MachineModel, valueLower: string): boolean {
  if (row.model.toLowerCase() === valueLower) return true;
  if (row.effort_variants) {
    return Object.values(row.effort_variants).some((variant) => variant.toLowerCase() === valueLower);
  }
  return false;
}

export function findMatchingModelRow(rows: MachineModel[], model: string): MachineModel | undefined {
  const value = model.trim().toLowerCase();
  if (!value) return undefined;
  return rows.find((row) => rowMatchesId(row, value));
}

export function variantEffortForModel(row: MachineModel | undefined, model: string): string | null {
  if (!row?.effort_variants) return null;
  const value = model.trim().toLowerCase();
  if (!value) return null;
  for (const [level, wireId] of Object.entries(row.effort_variants)) {
    if (wireId.toLowerCase() === value) return level;
  }
  return null;
}

export function searchModels(rows: MachineModel[], query: string): ModelSearch {
  const raw = query.trim();
  if (!raw) return { matches: rows, didYouMean: null, custom: null };
  const needle = normalizeModelText(raw);
  const rawLower = raw.toLowerCase();
  const exact = rows.find((row) => rowMatchesId(row, rawLower)) ?? null;
  const didYouMean = exact
    ? null
    : (rows.find(
        (row) => normalizeModelText(row.model) === needle || normalizeModelText(row.label) === needle,
      ) ?? null);
  const matches = rows.filter(
    (row) =>
      row !== didYouMean &&
      (normalizeModelText(row.model).includes(needle) ||
        normalizeModelText(row.label).includes(needle) ||
        normalizeModelText(row.upstream_provider).includes(needle)),
  );
  return { matches, didYouMean, custom: exact ? null : raw };
}

/** True when `model` is set and no listed or used row carries it. */
export function isUnlistedModel(rows: MachineModel[], model: string): boolean {
  const value = model.trim().toLowerCase();
  return value !== "" && !rows.some((row) => rowMatchesId(row, value));
}
