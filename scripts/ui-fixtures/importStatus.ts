/**
 * A new user's first import, shaped like the owner's own history: about 25,000
 * session files and 8.5 GB on one laptop (served by
 * /api/timeline/machines/import-status). "import-mid" is the laptop shipping
 * newest first with a rate; "import-asleep" is the same import after the lid
 * closed, which has to read as waiting and not as broken. "import-limit" is the
 * hosted workspace's import budget spent: the newest history is in, the rest
 * stays on the laptop, and new sessions still sync.
 */
import { FIRST_RUN_NOW } from "./firstRun";

const GB = 1024 ** 3;
const at = (minutesAgo: number): string => new Date(FIRST_RUN_NOW - minutesAgo * 60_000).toISOString();

export type ImportScene = "import-mid" | "import-asleep" | "import-limit";

export function buildImportStatusFixture(scene: ImportScene) {
  const asleep = scene === "import-asleep";
  const limit = scene === "import-limit";
  const shipped = asleep ? 3.1 * GB : limit ? 2.5 * GB : 2.0 * GB;
  const total = 8.5 * GB;
  return {
    generated_at: at(0),
    active: true,
    machines: [
      {
        device_id: "device-cinder",
        machine_name: "cinder",
        state: asleep ? "waiting_for_machine" : limit ? "limit_reached" : "running",
        sessions_found: 25_142,
        sessions_shipped: asleep ? 9_204 : limit ? 7_310 : 5_871,
        bytes_total: total,
        bytes_shipped: shipped,
        bytes_remaining: total - shipped,
        percent: Math.round((1000 * shipped) / total) / 10,
        rate_bytes_per_second: asleep || limit ? null : 0.62 * 1024 ** 2,
        eta_seconds: asleep || limit ? null : Math.round((total - shipped) / (0.62 * 1024 ** 2)),
        last_error: null,
        last_seen_at: asleep ? at(190) : at(0.4),
        report_age_seconds: asleep ? 190 * 60 : 24,
      },
    ],
    indexing: { indexed_sessions: asleep ? 8_650 : 4_960, lagging_sessions: asleep ? 0 : 911, complete: asleep },
  };
}
