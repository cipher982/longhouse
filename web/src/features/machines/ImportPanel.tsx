import type { ImportIndexing, MachineImportStatus } from "@/shared/api/index";
import { formatBytes, formatEta, relativeTime } from "./machinePresentation";
import { useImportStatus } from "./useImportStatus";
import "./ImportPanel.css";

const count = (value: number) => value.toLocaleString();

/** What this machine's import is doing, in one sentence a person can act on or ignore. */
export function importStateLine(item: MachineImportStatus): string {
  switch (item.state) {
    case "discovering":
      return `Looking through ${item.machine_name}'s history`;
    case "running": {
      const left = item.eta_seconds != null ? `${formatEta(item.eta_seconds)} left` : "Estimating the time left";
      return item.bytes_remaining != null ? `${formatBytes(item.bytes_remaining)} to go · ${left}` : left;
    }
    case "limit_reached": {
      const left = item.bytes_remaining ? `The other ${formatBytes(item.bytes_remaining)} of older history` : "Older history";
      return `${left} stays on ${item.machine_name}, so there is room for your new sessions. They keep syncing as you work.`;
    }
    case "waiting_for_machine": {
      const seen = item.last_seen_at ? ` Last heard from ${relativeTime(item.last_seen_at)}.` : "";
      return `${item.machine_name} is asleep or offline. The import picks up where it stopped when it is back.${seen}`;
    }
    case "paused":
      return `Import is paused on ${item.machine_name}.`;
    case "backpressured":
      return "Your Longhouse is busy with other work, so the import is going slowly for a moment.";
    case "blocked":
      if (item.last_error === "server_older_than_engine") {
        return `This Longhouse server is older than the Longhouse on ${item.machine_name}, so it refused the uploads. The import resumes once the server is updated.`;
      }
      return `A history file on ${item.machine_name} could not be read.${item.last_error ? ` (${item.last_error})` : ""}`;
    default:
      return "";
  }
}

function indexingLine(indexing: ImportIndexing | null | undefined): string | null {
  if (!indexing || indexing.complete || indexing.lagging_sessions === 0) return null;
  return `Search is catching up: ${count(indexing.indexed_sessions)} of ${count(indexing.indexed_sessions + indexing.lagging_sessions)} sessions searchable.`;
}

function MachineImport({ item }: { item: MachineImportStatus }) {
  const percent = item.percent ?? null;
  const found = item.sessions_found;
  const shipped = item.sessions_shipped;
  const label =
    found != null && shipped != null ? `${count(shipped)} of ${count(found)} sessions` : found != null ? `${count(found)} sessions found` : "Counting sessions";
  return (
    <li className="import-machine" data-testid={`import-machine-${item.device_id}`} data-state={item.state}>
      <div className="import-machine-head">
        <span className="import-machine-name">{item.machine_name}</span>
        <span className="import-machine-count">{label}</span>
      </div>
      <div
        className="import-bar"
        role="progressbar"
        aria-label={`Import from ${item.machine_name}`}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={percent ?? undefined}
        aria-valuetext={percent != null ? `${Math.floor(percent)} percent` : "Starting"}
        data-indeterminate={percent == null ? "true" : undefined}
      >
        <span className="import-bar-fill" style={percent != null ? { width: `${Math.max(1, Math.min(100, percent))}%` } : undefined} />
      </div>
      <p className="import-machine-line">{importStateLine(item)}</p>
    </li>
  );
}

/**
 * The first import of a big history, as a calm state rather than a slow app.
 * Newest sessions arrive first and open normally; this says the rest is on its
 * way and what, if anything, is holding it.
 */
export default function ImportPanel({ variant = "page" }: { variant?: "page" | "inline" }) {
  const { data } = useImportStatus();
  if (!data?.active) return null;
  // A spent budget is settled, not in progress: the Machines page says so, the timeline stays quiet.
  const machines = data.machines.filter(
    (item) => item.state !== "current" && item.state !== "unknown" && (variant === "page" || item.state !== "limit_reached"),
  );
  if (machines.length === 0) return null;
  // The timeline already says when search is behind; the Machines page does not.
  const search = variant === "page" ? indexingLine(data.indexing) : null;
  const settled = machines.every((item) => item.state === "limit_reached");
  return (
    <section className={`import-panel import-panel--${variant}`} role="status" aria-label="History import" data-testid="import-panel">
      <h2 className="import-title">{settled ? "Your newest history is imported" : "Importing your history"}</h2>
      <p className="import-sub">
        {settled
          ? "Your recent sessions are here and open normally."
          : "Your newest sessions are already here and open normally. Older ones fill in behind them."}
      </p>
      <ul className="import-machines">
        {machines.map((item) => (
          <MachineImport key={item.device_id} item={item} />
        ))}
      </ul>
      {search && <p className="import-search">{search}</p>}
    </section>
  );
}
