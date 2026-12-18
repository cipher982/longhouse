/**
 * Presentation helpers for the Machines page and the machine page. The status
 * words and tone themselves are served (`MachineSummary.status`, decided in
 * `routes_workspace/machines.rs` in the Runtime Host) so every client shows the
 * same line. Loading rules: the directory and summary load in parallel;
 * directory-backed identity, connection and launch actions render as soon as the
 * directory arrives, while activity and sync show as loading, never as invented
 * zeros. A failed summary keeps the directory facts; a failed refresh labels
 * retained facts with their last-known time and offers Retry; a failed directory
 * read never keeps an unqualified green online count. `data-ready` follows
 * directory content, `data-screenshot-ready` waits for the summary to settle.
 */
import type { MachineActivity, MachineDirectoryEntry, MachineSync } from "@/shared/api/index";
import { parseUTC } from "@/shared/lib/dateUtils";

const RELATIVE = new Intl.RelativeTimeFormat(undefined, { numeric: "auto" });

/** "just now", "3 minutes ago", "2 hours ago", "9 days ago"; null when unknown. */
export function relativeTime(value: string | null | undefined, now = Date.now()): string | null {
  if (!value) return null;
  const at = parseUTC(value).getTime();
  if (Number.isNaN(at)) return null;
  const seconds = Math.max(0, Math.round((now - at) / 1000));
  if (seconds < 45) return "just now";
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return RELATIVE.format(-minutes, "minute");
  const hours = Math.round(minutes / 60);
  if (hours < 24) return RELATIVE.format(-hours, "hour");
  return RELATIVE.format(-Math.round(hours / 24), "day");
}

/** "12h 32m", "3d 4h"; null when unknown. */
export function durationSince(value: string | null | undefined, now = Date.now()): string | null {
  if (!value) return null;
  const at = parseUTC(value).getTime();
  if (Number.isNaN(at) || at > now) return null;
  const minutes = Math.floor((now - at) / 60_000);
  if (minutes < 1) return "just now";
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h ${minutes % 60}m`;
  return `${Math.floor(hours / 24)}d ${hours % 24}h`;
}

/** Second line under a machine's name: how long it has held its connection, or when it last had one. */
export function connectionLine(machine: MachineDirectoryEntry, now = Date.now()): string {
  if (machine.online) {
    const held = durationSince(machine.connected_since, now);
    return held && held !== "just now" ? `online for ${held}` : "just connected";
  }
  const seen = relativeTime(machine.last_seen_at, now);
  return seen ? `last seen ${seen}` : "No connection evidence";
}

// Chart colours per provider, tuned for the dark ground: several brand
// colours (Cursor's near-black, Codex's cream) vanish as bar fills. iOS uses
// the same map.
const ACTIVITY_COLORS: Record<string, string> = {
  omp: "#A35BF5",
  claude: "#D97757",
  codex: "#7FB4FF",
  cursor: "#BDB3A0",
  opencode: "#9AA3A8",
  pi: "#F1BE58",
  antigravity: "#4F87ED",
  zai: "#B06E8A",
};

export function activityColor(provider: string): string {
  return ACTIVITY_COLORS[provider.toLowerCase()] ?? "#8A7862";
}

/** Providers by sessions in the window, most used first. */
export function providerTotals(activity: Pick<MachineActivity, "daily"> | null | undefined): Array<[string, number]> {
  const totals = new Map<string, number>();
  for (const day of activity?.daily ?? []) {
    for (const [provider, count] of Object.entries(day.by_provider ?? {})) {
      totals.set(provider, (totals.get(provider) ?? 0) + count);
    }
  }
  return [...totals.entries()].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]));
}

/**
 * The agents to show beside a machine: the ones it can start now, most used
 * first, then the ones it reports as signed out or missing (dimmed). An offline
 * machine reports none, so it shows the agents it ran in the window.
 */
export function machineAgents(
  machine: MachineDirectoryEntry,
  activity: Pick<MachineActivity, "daily"> | null | undefined,
): Array<{ provider: string; unavailable: boolean }> {
  const usage = new Map(providerTotals(activity));
  const byUsage = (a: string, b: string) => (usage.get(b) ?? 0) - (usage.get(a) ?? 0) || a.localeCompare(b);
  const launchable = machine.launch.providers.map((option) => option.provider).sort(byUsage);
  const unavailable = (machine.launch.unavailable_providers ?? [])
    .filter((item) => item.reason === "not_authenticated")
    .map((item) => item.provider)
    .filter((provider) => !launchable.includes(provider))
    .sort(byUsage);
  // Only a disconnected machine, which reports no agents at all, falls back to
  // what it ran; a connected one shows exactly what it reports.
  if (!machine.online) {
    return [...usage.keys()].map((provider) => ({ provider, unavailable: false }));
  }
  return [
    ...launchable.map((provider) => ({ provider, unavailable: false })),
    ...unavailable.map((provider) => ({ provider, unavailable: true })),
  ];
}

const IMPORTING_STATES: Record<string, true> = { discovering: true, inventory_ready: true, importing: true, backpressured: true };

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value >= 10 ? Math.round(value) : value.toFixed(1)} ${units[unit]}`;
}

/** History import in words; null while there is nothing worth saying. */
export function historyLine(sync: MachineSync | null | undefined): { text: string; tone: "live" | "attention" | "fault" | "plain" } {
  if (!sync) return { text: "No reports yet", tone: "plain" };
  const history = sync.history;
  const remaining = history.remaining_bytes ?? 0;
  const files = history.source_count != null ? `${history.source_count.toLocaleString()} files` : null;
  if (history.state === "current") {
    return { text: files ? `All imported · ${files}` : "All imported", tone: "live" };
  }
  if (history.state === "discovering") return { text: "Discovering history", tone: "plain" };
  if (IMPORTING_STATES[history.state]) {
    if (remaining > 0) return { text: `Importing · ${formatBytes(remaining)} left`, tone: "plain" };
    const remainingRecords = history.remaining_records ?? 0;
    if (remainingRecords > 0) return { text: `Importing · ${remainingRecords.toLocaleString()} records left`, tone: "plain" };
    return { text: "Finishing import", tone: "plain" };
  }
  if (history.state === "paused") return { text: "Paused", tone: "plain" };
  if (history.state === "blocked_source") return { text: "Blocked on a source file", tone: "attention" };
  if (history.state === "offline") return { text: "Machine offline", tone: "plain" };
  return { text: "Not reported", tone: "plain" };
}

export function isImporting(sync: MachineSync | null | undefined): boolean {
  if (!sync || sync.stale) return false;
  const history = sync.history;
  return Boolean(IMPORTING_STATES[history.state]);
}

/** The one command that brings a machine to the latest release. */
export const UPDATE_COMMAND = "curl -fsSL https://get.longhouse.ai/install.sh | bash";

export type UpdateNotice = {
  text: string;
  tone: "plain" | "attention";
  /** Shown only when the machine will not update itself. */
  command?: string;
};

/**
 * What to say about the Machine Agent's version. Null when there is nothing
 * worth saying: current, not reported, or a dev build that never self-updates.
 * `unknown` is never rounded to "up to date".
 */
export function updateNotice(sync: MachineSync | null | undefined): UpdateNotice | null {
  const update = sync?.update;
  if (!update) return null;
  const latest = update.latest_version ? ` ${update.latest_version}` : "";
  const staged = update.staged_version ? ` ${update.staged_version}` : "";
  const reason = update.blocked_reason;
  if (update.state === "restart_pending") {
    if (reason?.startsWith("supervisor_")) {
      return {
        text: `Update${staged} is installed, but this machine's service will not restart on its own. Run longhouse machine repair --repair-service.`,
        tone: "attention",
      };
    }
    return {
      text: `Update${staged} is installed. The Machine Agent restarts when no session is mid-turn.`,
      tone: "plain",
    };
  }
  if (update.state !== "available") return null;
  if (reason === "non_release_build") return null;
  if (reason === "macos_app_installed") {
    return {
      text: `Update${latest} is available. Longhouse.app is installed here, so it updates through the installer.`,
      tone: "attention",
      command: UPDATE_COMMAND,
    };
  }
  if (reason === "policy_notify" || reason === "policy_off" || update.policy === "notify" || update.policy === "off") {
    return {
      text: `Update${latest} is available. Auto-update is ${update.policy === "off" ? "off" : "set to notify only"} on this machine.`,
      tone: "attention",
      command: UPDATE_COMMAND,
    };
  }
  if (update.pinned_version) {
    return { text: `Held at ${update.pinned_version} by an operator pin. Latest is${latest}.`, tone: "plain" };
  }
  return { text: `Update${latest} is available. This machine installs it on its next check.`, tone: "plain" };
}

/** "about 3 hours": a remaining time a person can plan around, never a countdown. */
export function formatEta(seconds: number): string {
  const unit = (value: number, word: string) => `about ${value} ${word}${value === 1 ? "" : "s"}`;
  if (seconds < 90) return "about a minute";
  const minutes = Math.round(seconds / 60);
  if (minutes < 55) return unit(minutes, "minute");
  const hours = Math.round(seconds / 3600);
  if (hours < 36) return unit(hours, "hour");
  return unit(Math.round(seconds / 86_400), "day");
}

/** The one command that upgrades a self-hosted Runtime Host (`longhouse-server`, a uv tool). */
export const RUNTIME_HOST_UPGRADE_COMMAND = "uv tool upgrade longhouse";

/** The release of a build string: "0.1.95", "0.1.95 (7ac808c0)" and "0.1.95-dev+7ac808c0" are all [0, 1, 95]. */
export function releaseOf(version: string | null | undefined): [number, number, number] | null {
  const match = /^v?(\d+)\.(\d+)\.(\d+)/.exec((version ?? "").trim());
  return match ? [Number(match[1]), Number(match[2]), Number(match[3])] : null;
}

export type VersionNote = {
  text: string;
  /** What to run, and where ("on cinder", "on this server"). */
  command: string;
  where: string;
};

/**
 * A small plain note when a machine's Machine Agent and this Runtime Host run
 * different releases. Dev builds compare by release, never by commit. Null when
 * they match, when either side is unknown, or when the machine already shows an
 * update notice that says the same thing. A hosted Runtime Host is updated by
 * Longhouse, so an older one there has no command to offer.
 */
export function versionSkewNote(
  machineName: string,
  sync: MachineSync | null | undefined,
  runtimeHostVersion: string | null | undefined,
  { hosted = false }: { hosted?: boolean } = {},
): VersionNote | null {
  const machine = releaseOf(sync?.engine_version);
  const host = releaseOf(runtimeHostVersion);
  if (!machine || !host) return null;
  const order = machine[0] - host[0] || machine[1] - host[1] || machine[2] - host[2];
  if (order === 0) return null;
  const machineText = machine.join(".");
  const hostText = host.join(".");
  if (order < 0) {
    if (updateNotice(sync)) return null;
    return {
      text: `${machineName} runs Longhouse ${machineText}, older than this server's ${hostText}.`,
      command: UPDATE_COMMAND,
      where: `on ${machineName}`,
    };
  }
  if (hosted) return null;
  return {
    text: `This Longhouse server runs ${hostText}, older than Longhouse ${machineText} on ${machineName}.`,
    command: RUNTIME_HOST_UPGRADE_COMMAND,
    where: "on this server",
  };
}

/** Whether this page is served by a hosted Runtime Host, which Longhouse updates itself. */
export function servedByHostedRuntime(hostname: string = window.location.hostname): boolean {
  const host = hostname.toLowerCase();
  return host === "longhouse.ai" || host.endsWith(".longhouse.ai");
}
