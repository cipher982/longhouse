/**
 * Reasoning effort Longhouse launches a Console session with, per agent. The
 * server holds the same table and checks every launch against it
 * (`server/zerg/services/live_catalog_launch.py`, CONSOLE_EFFORT_LEVELS); an
 * agent missing here takes no effort and its own config decides.
 */
export const CONSOLE_EFFORT_LEVELS: Readonly<Record<string, readonly string[]>> = {
  claude: ["low", "medium", "high", "xhigh", "max"],
};

export const CONSOLE_EFFORT_DEFAULT: Readonly<Record<string, string>> = {
  claude: "high",
};

const LAST_EFFORT_KEY = "longhouse:launch:effort";

/** The level this browser last launched an agent with, else the default. */
export function initialConsoleEffort(provider: string): string | null {
  const levels = CONSOLE_EFFORT_LEVELS[provider];
  if (!levels) return null;
  try {
    const stored = JSON.parse(window.localStorage.getItem(LAST_EFFORT_KEY) ?? "{}") as Record<string, unknown>;
    const last = stored[provider];
    if (typeof last === "string" && levels.includes(last)) return last;
  } catch {
    // Storage is a convenience: fall through to the default.
  }
  return CONSOLE_EFFORT_DEFAULT[provider] ?? null;
}

export function rememberConsoleEffort(provider: string, effort: string): void {
  try {
    const stored = JSON.parse(window.localStorage.getItem(LAST_EFFORT_KEY) ?? "{}") as Record<string, unknown>;
    window.localStorage.setItem(LAST_EFFORT_KEY, JSON.stringify({ ...stored, [provider]: effort }));
  } catch {
    // Storage is a convenience: a launch never fails over it.
  }
}
