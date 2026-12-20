import { describe, expect, it } from "vitest";
import type { MachineDirectoryEntry, MachineSync } from "@/shared/api/index";
import {
  UPDATE_COMMAND,
  formatEta,
  historyLine,
  isImporting,
  machineAgents,
  releaseOf,
  servedByHostedRuntime,
  updateNotice,
  versionSkewNote,
} from "../machinePresentation";

function machine(overrides: Partial<MachineDirectoryEntry> = {}): MachineDirectoryEntry {
  return {
    device_id: "cinder",
    machine_name: "cinder",
    online: true,
    control_channel_status: "connected",
    launch: { providers: [{ provider: "claude" }], default_provider: "claude", blocked_by: null, unavailable_providers: [] },
    ...overrides,
  } as MachineDirectoryEntry;
}

const offline = { online: false, control_channel_status: "disconnected" as const, launch: { providers: [], blocked_by: "control_down" as const } };

describe("machineAgents", () => {
  it("orders launchable agents by use and keeps the reason for unavailable ones", () => {
    const agents = machineAgents(
      machine({
        launch: {
          providers: [{ provider: "claude" }, { provider: "omp" }],
          blocked_by: null,
          unavailable_providers: [
            { provider: "codex", reason: "not_authenticated", remediation: null },
            { provider: "pi", reason: "cli_missing", remediation: null },
          ],
        },
      }),
      { daily: [{ date: "2026-10-03", total: 5, by_provider: { omp: 4, claude: 1 } }] },
    );
    expect(agents).toEqual([
      { provider: "omp" },
      { provider: "claude" },
      { provider: "codex", reason: "not_authenticated" },
      { provider: "pi", reason: "cli_missing" },
    ]);
  });

  it("shows what an offline machine ran, since it reports no agents", () => {
    const agents = machineAgents(machine(offline), {
      daily: [{ date: "2026-10-01", total: 2, by_provider: { opencode: 2 } }],
    });
    expect(agents).toEqual([{ provider: "opencode" }]);
  });

  it("never lends a connected machine the agents it used to run", () => {
    const agents = machineAgents(
      machine({ launch: { providers: [], blocked_by: "providers_not_ready", unavailable_providers: [] } }),
      { daily: [{ date: "2026-10-01", total: 2, by_provider: { opencode: 2 } }] },
    );
    expect(agents).toEqual([]);
  });
});

describe("eligible-history completion", () => {
  function sync(state: string, remaining: number | null = null): MachineSync {
    return {
      stale: false,
      history: { state, source_count: null, remaining_bytes: remaining, remaining_records: remaining },
    } as MachineSync;
  }

  it.each(["discovering", "inventory_ready", "importing", "backpressured"])(
    "does not infer completion from missing or zero progress in %s",
    (state) => {
      for (const remaining of [null, 0]) {
        expect(historyLine(sync(state, remaining)).tone).not.toBe("live");
        expect(isImporting(sync(state, remaining))).toBe(true);
      }
    },
  );

  it("uses current as completion authority and does not treat stale progress as active import", () => {
    expect(historyLine(sync("current")).tone).toBe("live");
    expect(isImporting(sync("current"))).toBe(false);
    expect(isImporting({ ...sync("importing", 1000), stale: true })).toBe(false);
  });
});

type UpdateReport = NonNullable<MachineSync["update"]>;

function syncWith(update: Partial<UpdateReport> | null): MachineSync {
  return { update: update === null ? null : { state: "available", ...update } } as MachineSync;
}

describe("updateNotice", () => {
  it("says nothing when current, unreported or unknown", () => {
    expect(updateNotice(null)).toBeNull();
    expect(updateNotice(syncWith(null))).toBeNull();
    expect(updateNotice(syncWith({ state: "current", policy: "apply" }))).toBeNull();
    expect(updateNotice(syncWith({ state: "unknown", policy: "apply" }))).toBeNull();
  });

  it("an auto-updating machine promises no command", () => {
    const notice = updateNotice(syncWith({ latest_version: "0.1.95", policy: "apply" }));
    expect(notice?.text).toContain("0.1.95");
    expect(notice?.text).toContain("installs it on its next check");
    expect(notice?.command).toBeUndefined();
  });

  it("gives the one command when auto-update is off or notify-only", () => {
    for (const [policy, blocked] of [["off", "policy_off"], ["notify", "policy_notify"]] as const) {
      const notice = updateNotice(syncWith({ latest_version: "0.1.95", policy, blocked_reason: blocked }));
      expect(notice?.command).toBe(UPDATE_COMMAND);
      expect(notice?.tone).toBe("attention");
    }
  });

  it("sends a Mac with the app through the installer", () => {
    const notice = updateNotice(
      syncWith({ latest_version: "0.1.95", policy: "apply", blocked_reason: "macos_app_installed" }),
    );
    expect(notice?.text).toContain("Longhouse.app");
    expect(notice?.command).toBe(UPDATE_COMMAND);
  });

  it("explains a restart that waits for a running turn, and a pin", () => {
    const waiting = updateNotice(
      syncWith({ state: "restart_pending", staged_version: "0.1.95", blocked_reason: "restart_waiting_for_idle" }),
    );
    expect(waiting?.text).toContain("no session is mid-turn");
    expect(waiting?.command).toBeUndefined();
    const stuck = updateNotice(
      syncWith({ state: "restart_pending", staged_version: "0.1.95", blocked_reason: "supervisor_would_not_restart" }),
    );
    expect(stuck?.tone).toBe("attention");
    expect(updateNotice(syncWith({ latest_version: "0.1.95", policy: "apply", pinned_version: "0.1.90" }))?.text).toContain("pin");
  });

  it("never nags a dev build", () => {
    expect(updateNotice(syncWith({ latest_version: "0.1.95", policy: "apply", blocked_reason: "non_release_build" }))).toBeNull();
  });
});

describe("formatEta", () => {
  it("reads as a rough time a person can plan around", () => {
    expect(formatEta(40)).toBe("about a minute");
    expect(formatEta(20 * 60)).toBe("about 20 minutes");
    expect(formatEta(3 * 3600 + 600)).toBe("about 3 hours");
    expect(formatEta(5400 * 2)).toBe("about 3 hours");
    expect(formatEta(2 * 86_400)).toBe("about 2 days");
  });
});

describe("versionSkewNote", () => {
  const engine = (engine_version: string | null, update: MachineSync["update"] = null) =>
    ({ engine_version, update }) as MachineSync;

  it("reads the release from release, dev and display build strings", () => {
    expect(releaseOf("0.1.95")).toEqual([0, 1, 95]);
    expect(releaseOf("0.1.95 (7ac808c0)")).toEqual([0, 1, 95]);
    expect(releaseOf("0.1.95-dev+7ac808c0.dirty")).toEqual([0, 1, 95]);
    expect(releaseOf("unknown")).toBeNull();
    expect(releaseOf(null)).toBeNull();
  });

  it("says nothing when the releases match, even across commits and channels", () => {
    expect(versionSkewNote("cinder", engine("0.1.95-dev+aaaaaaaa"), "0.1.95 (bbbbbbbb)")).toBeNull();
    expect(versionSkewNote("cinder", engine(null), "0.1.95")).toBeNull();
    expect(versionSkewNote("cinder", engine("0.1.95"), null)).toBeNull();
  });

  it("names the installer on the machine when the machine is older", () => {
    expect(versionSkewNote("cinder", engine("0.1.94 (aaaaaaaa)"), "0.1.95-dev+bbbbbbbb")).toEqual({
      text: "cinder runs Longhouse 0.1.94, older than this server's 0.1.95.",
      command: UPDATE_COMMAND,
      where: "on cinder",
    });
    // The update notice already says it; no second line.
    expect(versionSkewNote("cinder", engine("0.1.94", { state: "available", latest_version: "0.1.95", policy: "notify" }), "0.1.95")).toBeNull();
  });

  it("names uv tool upgrade on the server when the Runtime Host is older", () => {
    expect(versionSkewNote("cinder", engine("0.1.96"), "0.1.95-dev+bbbbbbbb")).toEqual({
      text: "This Longhouse server runs 0.1.95, older than Longhouse 0.1.96 on cinder.",
      command: "uv tool upgrade longhouse",
      where: "on this server",
    });
    // Longhouse updates a hosted Runtime Host; there is nothing to run.
    expect(versionSkewNote("cinder", engine("0.1.96"), "0.1.95", { hosted: true })).toBeNull();
    expect(servedByHostedRuntime("david010.longhouse.ai")).toBe(true);
    expect(servedByHostedRuntime("127.0.0.1")).toBe(false);
  });
});
