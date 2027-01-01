import { useState } from "react";
import { Link, useLocation, useNavigate } from "react-router";
import { newSessionPath } from "@/features/launch/newSessionPath";
import ConnectMachine from "@/features/machines/ConnectMachine";
import { MachineImport } from "@/features/machines/ImportPanel";
import { useImportStatus } from "@/features/machines/useImportStatus";
import { useMachineDirectory } from "@/features/machines/useMachines";
import { getProviderLabel } from "@/shared/lib/providers";
import { Button } from "@/shared/ui";

// An empty session list says nothing about whether setup is complete. The
// directory stream can report approval long before the first transcript.
export function TimelineSetup({ refreshSessions }: { refreshSessions: () => Promise<unknown> }) {
  const navigate = useNavigate();
  const location = useLocation();
  const fromSetup = new URLSearchParams(location.search).get("setup") === "1";
  const [showInstaller, setShowInstaller] = useState(!fromSetup && location.state?.setupApproved !== true);
  const directory = useMachineDirectory();
  const machines = directory.data?.machines ?? [];
  const history = useImportStatus({ enabled: machines.length > 0 });
  const [checked, setChecked] = useState(false);
  const [checking, setChecking] = useState(false);

  async function check() {
    setChecking(true);
    try {
      const [result] = await Promise.all([
        directory.refetch(),
        refreshSessions(),
        machines.length ? history.refetch() : undefined,
      ]);
      setChecked(!result.isError && !result.data?.machines?.length);
    } finally {
      setChecking(false);
    }
  }

  const refresh = (
    <Button variant="ghost" size="sm" onClick={check} disabled={checking}>
      {checking ? "Checking…" : machines.length ? "Check again" : "Check connection"}
    </Button>
  );

  if (!directory.data) {
    return (
      <div className="sessions-hero-empty" role="status">
        {directory.isError ? <><p>Longhouse couldn’t check your machines.</p>{refresh}</> : "Checking your machines…"}
      </div>
    );
  }

  // Approval is complete before the installer starts the Machine Agent.
  if (!machines.length && !showInstaller) {
    return (
      <section className="sessions-hero-empty">
        <h1>Waiting for your machine</h1>
        <p>{fromSetup
          ? "Check the setup terminal for progress. Your first session will appear here as soon as it arrives."
          : "Finish setup in the app or terminal on your computer. This page updates when it connects."}</p>
        <div className="sessions-guided-actions">
          {refresh}
          <Button variant="ghost" size="sm" onClick={() => setShowInstaller(true)}>Show setup instructions</Button>
        </div>
        <span role="status">{directory.isError ? "Couldn’t refresh your machines." : checked ? "Still waiting for a connection." : null}</span>
      </section>
    );
  }

  if (!machines.length) {
    return (
      <section className="sessions-hero-empty">
        <h1>Connect your first machine</h1>
        <p>Longhouse runs tasks on the computer where you use your coding agents. You choose which projects sync.</p>
        <div className="sessions-guided-steps"><ConnectMachine /></div>
        <div className="sessions-guided-actions">
          <span role="status">
            {directory.isError ? "Couldn’t refresh your machines." : checked
              ? "No machine yet. Finish setup and approve the browser request."
              : "Waiting for a machine to connect"}
          </span>
          {refresh}
        </div>
      </section>
    );
  }

  const ready = machines.find((machine) => machine.online && machine.launch.providers.length > 0);
  const online = ready ?? machines.find((machine) => machine.online);
  const machine = online ?? machines[0];
  const imports = history.data?.machines.filter((item) =>
    item.state !== "unknown" && item.state !== "current" && machines.some((entry) => entry.device_id === item.device_id)
  ) ?? [];
  const details = machines.length === 1 ? `/machines/${encodeURIComponent(machine.device_id)}` : "/machines";
  const hint = machine.status.hint;
  return (
    <section className="sessions-hero-empty">
      <h1>{online ? `${online.machine_name} is connected` : machines.length > 1 ? "Your machines are offline" : `${machine.machine_name} is offline`}</h1>
      {imports.length > 0 ? (
        <section className="import-panel" role="status" aria-label="History import" data-testid="import-panel">
          <ul className="import-machines">
            {imports.map((item) => <MachineImport key={item.device_id} item={item} />)}
          </ul>
        </section>
      ) : !online ? (
        <p>{hint || "Open Longhouse on your computer to reconnect. Your sessions will appear here when they sync."}</p>
      ) : fromSetup ? (
        <p role="status">Waiting for the first session. If you chose only new sessions, start one on {machine.machine_name}.
          Check your selection with <code>longhouse machine scope</code>.</p>
      ) : (
        <>
          <p>To check which sessions sync, run <code>longhouse machine scope</code> on {machine.machine_name}.
            It shows how many sessions are still local.</p>
          <p>To include past sessions from one project, replace the path in{" "}
            <code>longhouse machine scope --project ~/git/app</code>. Check for secrets before uploading.</p>
          <p>Using the Mac app? Select <strong>Choose projects</strong> in the Longhouse menu.</p>
        </>
      )}
      {directory.isError || history.isError ? <p role="status">Couldn’t refresh the connection or import status.</p> : null}
      {ready ? (
        <>
          <p>Ready to start with {ready.launch.providers.map(({ provider }) => getProviderLabel(provider)).join(" · ")}</p>
          <Button variant="primary" onClick={() => navigate(newSessionPath(ready.device_id))} data-testid="timeline-empty-start-session">
            Start a session
          </Button>
        </>
      ) : online ? <p>{hint || "To start a session, install a supported agent such as Claude Code or Codex and sign in on this machine."}</p> : null}
      <div className="sessions-guided-actions">
        <Link to={details}>{machines.length === 1 ? "Machine details" : "View machines"}</Link>
        {refresh}
      </div>
    </section>
  );
}
