/**
 * Reasoning effort levels, and the level last picked per model in this browser
 * (what the picker offers when you switch models). Matches `server/zerg/services/model_identity.py`.
 */
export const CONSOLE_EFFORT_LEVELS: Readonly<Record<string, readonly string[]>> = {
  claude: ["low", "medium", "high", "xhigh", "max"],
  codex: ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
  omp: ["off", "minimal", "low", "medium", "high", "xhigh", "max", "auto"],
  pi: ["off", "minimal", "low", "medium", "high", "xhigh", "max"],
};

const MODEL_EFFORT_KEY = "longhouse:model:effort:v1";

export function formatEffortLabel(level: string | null | undefined): string {
  const clean = (level ?? "").trim().toLowerCase();
  if (!clean) return "";
  return clean;
}

/** Short label for crowded 7+ stop reasoning sliders (matches iOS). */
export function formatCompactEffortLabel(level: string | null | undefined): string {
  const clean = formatEffortLabel(level);
  if (clean === "minimal") return "min";
  if (clean === "medium") return "med";
  return clean;
}

export function effortSignalBars(level: string | null | undefined): number {
  switch ((level ?? "").trim().toLowerCase()) {
    case "off":
    case "none":
      return 0;
    case "minimal":
    case "low":
      return 1;
    case "medium":
    case "auto":
      return 2;
    case "high":
      return 3;
    case "xhigh":
    case "max":
    case "ultra":
    case "thinking":
      return 4;
    default:
      return 2;
  }
}

export function readModelEffort(provider: string, model: string): string | null {
  const key = `${provider.toLowerCase()}::${model.trim().toLowerCase()}`;
  try {
    const stored = JSON.parse(window.localStorage.getItem(MODEL_EFFORT_KEY) ?? "{}") as Record<string, unknown>;
    const value = stored[key];
    return typeof value === "string" && value.trim() ? value.trim().toLowerCase() : null;
  } catch {
    return null;
  }
}

export function rememberModelEffort(provider: string, model: string, effort: string): void {
  const cleanModel = model.trim().toLowerCase();
  const cleanEffort = effort.trim().toLowerCase();
  if (!cleanModel || !cleanEffort) return;
  const key = `${provider.toLowerCase()}::${cleanModel}`;
  try {
    const stored = JSON.parse(window.localStorage.getItem(MODEL_EFFORT_KEY) ?? "{}") as Record<string, unknown>;
    window.localStorage.setItem(MODEL_EFFORT_KEY, JSON.stringify({ ...stored, [key]: cleanEffort }));
  } catch {
    // Storage is a convenience.
  }
}

export function clearModelEffort(provider: string, model: string): void {
  const cleanModel = model.trim().toLowerCase();
  if (!cleanModel) return;
  const key = `${provider.toLowerCase()}::${cleanModel}`;
  try {
    const stored = JSON.parse(window.localStorage.getItem(MODEL_EFFORT_KEY) ?? "{}") as Record<string, unknown>;
    if (!(key in stored)) return;
    const next = { ...stored };
    delete next[key];
    window.localStorage.setItem(MODEL_EFFORT_KEY, JSON.stringify(next));
  } catch {
    // Storage is a convenience.
  }
}
