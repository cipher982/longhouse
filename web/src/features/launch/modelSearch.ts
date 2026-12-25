import type { MachineModel, MachineProviderModels } from "@/shared/api/index";
import { CONSOLE_EFFORT_LEVELS } from "@/shared/lib/consoleEffort";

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
  /** Rows whose id, label, route, or description contains the query, in served order. */
  matches: MachineModel[];
  /** A row the query names in another spelling (claude-opus-5.5 for claude-opus-5-5). */
  didYouMean: MachineModel | null;
  /** The typed id offered for first-class custom selection and testing. */
  custom: string | null;
};

const VARIANT_EFFORT_SUFFIX_RE = /^(.+?)-(low|medium|high|xhigh|max)$/i;

/** Stable pin identifier for a row (base slug for effort-variant rows so pinning covers all tiers). */
export function pinIdForRow(row: MachineModel): string {
  if (row.effort_variants && Object.keys(row.effort_variants).length > 0) {
    const match = VARIANT_EFFORT_SUFFIX_RE.exec(row.model);
    if (match?.[1]) return match[1];
  }
  return row.model;
}

export function rowMatchesPin(row: MachineModel, pin: string): boolean {
  const pinLower = pin.trim().toLowerCase();
  if (!pinLower) return false;
  if (row.model.toLowerCase() === pinLower) return true;
  if (pinIdForRow(row).toLowerCase() === pinLower) return true;
  if (row.label && row.label.toLowerCase() === pinLower) return true;
  if (row.effort_variants) {
    if (Object.values(row.effort_variants).some((v) => v.toLowerCase() === pinLower)) {
      return true;
    }
  }
  return false;
}

function rowMatchesId(row: MachineModel, valueLower: string): boolean {
  const rowModelLower = row.model.toLowerCase();
  if (rowModelLower === valueLower) return true;
  if (row.effort_variants) {
    if (Object.values(row.effort_variants).some((variant) => variant.toLowerCase() === valueLower)) {
      return true;
    }
  }
  // Route-prefixed wire ids (e.g. "amazon-bedrock/global.openai.gpt-6.2-sol")
  // match an unprefixed session model id ("global.openai.gpt-6.2-sol").
  if (!valueLower.includes("/") && rowModelLower.endsWith(`/${valueLower}`)) {
    return true;
  }
  return false;
}

export function findMatchingModelRow(rows: MachineModel[], model: string): MachineModel | undefined {
  const value = model.trim().toLowerCase();
  if (!value) return undefined;
  return (
    rows.find((row) => row.model.toLowerCase() === value) ??
    rows.find((row) => rowMatchesId(row, value))
  );
}

/** The effort to send beside `model`: null when it takes none, or carries it in its id. */
export function effortToSend(
  catalog: MachineProviderModels | null,
  provider: string,
  model: string,
  effort: string | null | undefined,
): string | null {
  if (!effort) return null;
  const row = findMatchingModelRow(catalog?.models ?? [], model);
  if (row?.effort_variants) return null;
  const levels = row?.efforts?.length
    ? row.efforts
    : catalog?.default_efforts?.length
      ? catalog.default_efforts
      : (CONSOLE_EFFORT_LEVELS[provider] ?? []);
  return levels.includes(effort) ? effort : null;
}

export function variantEffortForModel(row: MachineModel | undefined, model: string): string | null {
  const value = model.trim().toLowerCase();
  if (!value) return null;
  if (row?.effort_variants) {
    for (const [level, wireId] of Object.entries(row.effort_variants)) {
      if (wireId.toLowerCase() === value) return level;
    }
  }
  // Fallback when a variant-encoded id is displayed without an effort_variants map.
  if (row && !row.efforts?.length && row.label && row.label.toLowerCase() !== value) {
    const match = VARIANT_EFFORT_SUFFIX_RE.exec(value);
    if (match && match[1].toLowerCase() === row.label.toLowerCase()) {
      return match[2].toLowerCase();
    }
  }
  return null;
}

/**
 * True when the input looks like a full wire model id (contains a separator
 * such as `-`, `/`, `:`, or `.` and no spaces), rather than a casual search word
 * like `"sol"` or `"astra"`.
 */
function looksLikeExplicitModelId(raw: string): boolean {
  return raw.length >= 4 && !/\s/.test(raw) && /[-/:.]/.test(raw);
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
        (row) =>
          normalizeModelText(row.model) === needle ||
          normalizeModelText(row.label) === needle ||
          normalizeModelText(pinIdForRow(row)) === needle,
      ) ?? null);
  const matches = rows.filter(
    (row) =>
      row !== didYouMean &&
      (normalizeModelText(row.model).includes(needle) ||
        normalizeModelText(row.label).includes(needle) ||
        normalizeModelText(row.upstream_provider).includes(needle) ||
        normalizeModelText(row.description).includes(needle)),
  );
  // A short search fragment like "sol" or "astra" shouldn't show a noisy custom row;
  // an explicit wire id like "gpt-6.4-astra" or "bedrock/custom-v1" is always offered
  // whenever no row matches it verbatim.
  const hasAnyHit = exact !== null || matches.length > 0 || didYouMean !== null;
  const showCustom = exact === null && (!hasAnyHit || (didYouMean === null && looksLikeExplicitModelId(raw)));
  return { matches, didYouMean, custom: showCustom ? raw : null };
}

/** True when `model` is set and no listed or used row carries it. */
export function isUnlistedModel(rows: MachineModel[], model: string): boolean {
  const value = model.trim().toLowerCase();
  return value !== "" && !rows.some((row) => rowMatchesId(row, value));
}
