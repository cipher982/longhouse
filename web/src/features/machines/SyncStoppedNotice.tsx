import { useQuery } from "@tanstack/react-query";
import { Link } from "react-router";
import { listMachineSummaries } from "@/shared/api/index";
import { MACHINE_SUMMARIES_QUERY_KEY, useMachineDirectory } from "./useMachines";

/**
 * One line on the Timeline when no machine is connected and a machine's
 * served status says its sync has stopped (a one-shot import where nothing
 * keeps the Machine Agent running). The words come from the served status,
 * so the Timeline and the Machines page never disagree. While any machine is
 * connected nothing is fetched: the directory is already pushed app-wide.
 * No poll: a directory change invalidates the summaries, and focus refetches.
 */
export default function SyncStoppedNotice() {
  const directory = useMachineDirectory();
  const noneConnected = directory.data?.machines !== undefined && !directory.data.machines.some((machine) => machine.online);
  const { data } = useQuery({
    queryKey: MACHINE_SUMMARIES_QUERY_KEY,
    queryFn: () => listMachineSummaries(14),
    enabled: noneConnected,
    staleTime: 10_000,
    retry: false,
  });
  if (!noneConnected) return null;
  const stopped = (data?.machines ?? []).filter(
    (summary) => !summary.machine.online && summary.status.tone === "attention" && summary.status.hint,
  );
  if (stopped.length === 0) return null;
  return (
    <>
      {stopped.map(({ machine, status }) => (
        <div key={machine.device_id} className="sessions-llm-hint" role="status" data-testid={`timeline-sync-stopped-${machine.device_id}`}>
          {status.hint}.{" "}
          <Link to={`/machines/${encodeURIComponent(machine.device_id)}`}>Machine details</Link>
        </div>
      ))}
    </>
  );
}
