import { useEffect, useRef, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useMachineModels } from "@/features/launch/ModelPicker";
import { effortToSend, findMatchingModelRow, variantEffortForModel } from "@/features/launch/modelSearch";
import { createSessionContinuation, previewAgentHandoff, type SessionContinuationTarget } from "@/shared/api/agents";
import { formatEffortLabel } from "@/shared/lib/consoleEffort";
import { getProviderLabel } from "@/shared/lib/providers";
import "./agent-handoff.css";

interface Props {
  sessionId: string;
  origin: SessionContinuationTarget;
  currentProvider?: string | null;
  initialAgent?: string;
  cwd: string;
  draft: string;
  active: boolean;
  onClose: () => void;
  onContinued: (id: string) => void;
}

export function AgentHandoffDialog({
  sessionId,
  origin,
  currentProvider,
  initialAgent,
  cwd,
  draft,
  active,
  onClose,
  onContinued,
}: Props) {
  const dialog = useRef<HTMLDialogElement>(null);
  const attempt = useRef<{ key: string; id: string } | null>(null);
  const defaultAgent =
    initialAgent && origin.other_providers?.includes(initialAgent)
      ? initialAgent
      : (origin.other_providers?.[0] ?? "");
  const [agent, setAgent] = useState(defaultAgent);
  const [pickedModel, setModel] = useState<string | null>(null);
  const [folder, setFolder] = useState(cwd);
  const [message, setMessage] = useState(draft.trim() || "Continue where the previous agent stopped. Check the current changes first, then finish the remaining work.");
  const [sending, setSending] = useState(false);
  const [error, setError] = useState("");
  const { data: catalog, settled } = useMachineModels(origin.device_id, agent);
  // What a new session with this agent starts on. Cursor and Antigravity keep
  // the effort in the id, so the recommended id can be one of a row's variants.
  const recommended = catalog?.recommended_model ?? "";
  const startRow = findMatchingModelRow(catalog?.models ?? [], recommended);
  const startEffort = effortToSend(catalog, agent, recommended, catalog?.recommended_effort);
  const startEffortShown = startEffort ?? variantEffortForModel(startRow, recommended);
  const model = pickedModel ?? (startRow ? recommended : "");
  const effort = startRow && model === recommended ? startEffort : null;
  const preview = useQuery({
    queryKey: ["agent-handoff", sessionId],
    queryFn: () => previewAgentHandoff(sessionId),
    retry: false,
    gcTime: 0,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  });
  useEffect(() => {
    const node = dialog.current;
    if (node && !node.open) {
      if (node.showModal) node.showModal();
      else node.setAttribute("open", "");
    }
  }, []);

  const invalid = !message.trim() || !folder.trim() || message.trimStart().startsWith("/") ||
    !origin.other_providers?.includes(agent) || preview.isFetching || preview.isError ||
    (pickedModel === null && !settled);
  async function submit() {
    if (invalid || sending || !preview.data) return;
    const settings = {
      target_provider: agent,
      target_device_id: origin.device_id,
      target_cwd: folder.trim(),
      model: model || null,
      ...(effort ? { effort } : {}),
      message: message.trim(),
      handoff_digest: preview.data.digest,
    };
    const key = JSON.stringify(settings);
    if (attempt.current?.key !== key) attempt.current = { key, id: crypto.randomUUID() };
    setSending(true);
    setError("");
    try {
      const created = await createSessionContinuation(sessionId, { ...settings, client_request_id: attempt.current.id });
      onContinued(created.session_id);
    } catch (err) {
      setSending(false);
      setError(err instanceof Error ? err.message : "Could not start the new session.");
    }
  }

  const targetAgentLabel = agent ? getProviderLabel(agent) : "another agent";
  const currentAgentLabel = currentProvider ? getProviderLabel(currentProvider) : "current";

  return (
    <dialog className="agent-handoff" ref={dialog} aria-labelledby="handoff-title" onCancel={(event) => {
      event.preventDefault();
      if (!sending) onClose();
    }}>
      <h2 id="handoff-title">{agent ? `Fork to ${targetAgentLabel}` : "Fork to another agent"}</h2>
      <p>
        You are about to fork this conversation into a new {targetAgentLabel} session on {origin.machine_name}.
        The original {currentAgentLabel} session stays intact, and both sessions can edit the same files.
      </p>
      {active && <strong>The original agent is still working. Edits in the same folder could conflict.</strong>}
      <fieldset disabled={sending}>
        <label>Agent
          <select value={agent} onChange={(event) => { setAgent(event.target.value); setModel(null); }}>
            {origin.other_providers?.map((id) => <option key={id} value={id}>{getProviderLabel(id)}</option>)}
          </select>
        </label>
        <label>Model
          <select value={model} onChange={(event) => setModel(event.target.value)}>
            <option value="">Default{catalog?.default ? ` · ${catalog.default.label}` : ""}</option>
            {catalog?.models.map((row) => <option key={row.model} value={row === startRow ? recommended : row.model}>
              {row.label || row.model}{row.upstream_provider ? ` · ${row.upstream_provider}` : ""}
              {row === startRow && startEffortShown ? ` · ${formatEffortLabel(startEffortShown)}` : ""}
            </option>)}
          </select>
        </label>
        <label>Working directory
          <input value={folder} list="handoff-folders" onChange={(event) => setFolder(event.target.value)} />
          <datalist id="handoff-folders">{origin.workspaces.map((path) => <option key={path}>{path}</option>)}</datalist>
        </label>
        <label>First message
          <textarea rows={3} value={message} onChange={(event) => setMessage(event.target.value)} />
        </label>
        {message.trimStart().startsWith("/") && <span>Send a message before using slash commands.</span>}
        {preview.isFetching ? <span>Preparing history…</span> : preview.isError ? (
          <span role="alert">Couldn’t load the conversation.</span>
        ) : preview.data && (
          <>
            <span>{getProviderLabel(agent)} will receive this message and selected history. Attachments stay here.</span>
            <details>
              <summary>Review handoff · about {preview.data.estimated_tokens.toLocaleString()} tokens</summary>
              <pre>{preview.data.text}</pre>
            </details>
          </>
        )}
        {error && <span role="alert">{error}</span>}
        {(error || preview.isError) && <button type="button" onClick={() => { setError(""); void preview.refetch(); }}>Refresh handoff</button>}
        <footer>
          <button type="button" onClick={onClose}>Cancel</button>
          <button type="button" disabled={invalid || !preview.data} onClick={() => void submit()}>
            {sending ? "Starting…" : `Fork to ${getProviderLabel(agent)}`}
          </button>
        </footer>
      </fieldset>
    </dialog>
  );
}
