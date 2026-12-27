import { beginJourney, failureReason } from "../../shared/api/clientJourney";
/**
 * Starting a session: the one launch implementation. The new-session pane
 * (`NewSessionComposer`) renders it; the Timeline, the rail and the Machines
 * page all open that pane rather than keeping their own launcher.
 *
 * A Console session is created empty, so a prompt typed here (and any pasted
 * images) is sent as the session's first input right after the create returns.
 *
 * The server decides what the form starts on, from the sessions the owner
 * started on any client (`launch_defaults.rs`): `launch.is_default`,
 * `launch.default_provider`, `recommended_model` and the first workspace. The
 * browser remembers none of it. State here holds only what the reader picked;
 * everything else is read from the server's latest answer, so an untouched
 * form is never stale.
 */
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { agentSessionWorkspaceQueryOptions } from "@/shared/api/useAgentSessions";
import { syncTranscript } from "@/shared/transcript/sync";
import { useQuery, useQueryClient } from "@tanstack/react-query";

import {
  ApiError,
  createConsoleSession,
  fetchSessionInput,
  fetchWorkspaceSuggestions,
  postSessionInput,
  postSessionInputMultipart,
  type MachineDirectoryEntry,
  type MachineProviderModels,
} from "@/shared/api/index";
import { newClientRequestId, persistInputOutbox } from "@/features/session/chat/inputOutboxStorage";
import { useMachineModels } from "./ModelPicker";
import { lastSeenLabel } from "@/features/machines/machineStatus";
import { MACHINE_DIRECTORY_QUERY_KEY, useMachineDirectory } from "@/features/machines/useMachines";
import { useComposerAttachments } from "@/features/session/chat/useComposerAttachments";
import { effortToSend, findMatchingModelRow } from "./modelSearch";

const WORKSPACE_LIMIT = 30;
/** The machine's own home folder; its Machine Agent expands it. */
export const HOME_FOLDER = "~";

function portablePath(path: string) {
  return path.trim().replace(/^\/(?:Users|home)\/[^/]+(?=\/|$)/, "~").replace(/\/+$/, "");
}

function normalizeGitRepo(gitRepo: string | null | undefined): string | null {
  let raw = (gitRepo ?? "").trim().toLowerCase();
  if (!raw) return null;
  for (const prefix of ["https://", "http://", "ssh://"]) {
    if (raw.startsWith(prefix)) {
      raw = raw.slice(prefix.length);
      break;
    }
  }
  if (raw.startsWith("git@")) {
    raw = raw.slice(4);
    const colon = raw.indexOf(":");
    if (colon !== -1) raw = `${raw.slice(0, colon)}/${raw.slice(colon + 1)}`;
  }
  raw = raw.replace(/\/+$/, "");
  if (raw.endsWith(".git")) raw = raw.slice(0, -4);
  return raw || null;
}

export function machineCanLaunch(m: MachineDirectoryEntry): boolean {
  return m.launch.providers.length > 0;
}

export function launchProvidersForMachine(m: MachineDirectoryEntry): string[] {
  return m.launch.providers.map((option) => option.provider);
}

type Workspace = Awaited<ReturnType<typeof fetchWorkspaceSuggestions>>["workspaces"][number];

/** The folder on another machine that is the same checkout as `from`, if exactly one is. */
function matchingWorkspace(workspaces: Workspace[], from: { path: string; repo: string | null }): string | undefined {
  const { path, repo } = from;
  const sameRepo = repo ? workspaces.filter((w) => normalizeGitRepo(w.git_repo) === repo) : [];
  const candidates = sameRepo.length ? sameRepo : workspaces.filter((w) => !repo || !normalizeGitRepo(w.git_repo));
  const samePath = candidates.filter((w) => portablePath(w.path) === portablePath(path));
  if (samePath.length === 1) return samePath[0].path;
  return sameRepo.length === 1 ? sameRepo[0].path : undefined;
}

type ModelChoice = { deviceId: string; model: string; effort: string | null };

/**
 * A model picked by hand on one machine holds on another only when that
 * machine lists it. OMP, Pi and OpenCode ids also name the account that pays,
 * which belongs to the machine, so theirs never move.
 */
function choiceHolds(choice: ModelChoice, deviceId: string, catalog: MachineProviderModels | null): boolean {
  if (choice.deviceId === deviceId) return true;
  if (!catalog || catalog.multi_provider) return false;
  const row = findMatchingModelRow(catalog.models, choice.model);
  return row?.source === "machine" && !row.update_required;
}

// The server accepts caller-selected UUIDs. crypto.randomUUID is unavailable
// on plain HTTP, including a trusted machine on the local network.
function launchUuid(): string {
  if (globalThis.crypto.randomUUID) return globalThis.crypto.randomUUID();
  const bytes = globalThis.crypto.getRandomValues(new Uint8Array(16));
  bytes[6] = (bytes[6] & 15) | 64;
  bytes[8] = (bytes[8] & 63) | 128;
  const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
  return [hex.slice(0, 8), hex.slice(8, 12), hex.slice(12, 16), hex.slice(16, 20), hex.slice(20)].join("-");
}

export interface FirstInputFailure {
  sessionId: string;
  error: string;
}

type LaunchAttempt = { session_id: string; thread_id: string; inputId: string; started?: string };
const PENDING_LAUNCH = "longhouse.pendingLaunch.v1";

// Only an explicit retry of the same draft in this tab reuses an attempt.
// A reload or remount alone must never send input.
function restoreLaunch(draft: string): LaunchAttempt | null {
  try {
    const value = JSON.parse(sessionStorage.getItem(PENDING_LAUNCH) ?? "null");
    if (value?.draft === draft && value?.attempt?.session_id && value.attempt.thread_id && value.attempt.inputId) {
      return value.attempt;
    }
  } catch {
    // Storage may be unavailable. In-memory retries still use the same IDs.
  }
  return null;
}

function saveLaunch(draft: string, attempt: LaunchAttempt | null) {
  try {
    if (attempt) sessionStorage.setItem(PENDING_LAUNCH, JSON.stringify({ draft, attempt }));
    else sessionStorage.removeItem(PENDING_LAUNCH);
  } catch {
    // The durable message outbox is checked separately before delivery.
  }
}

export function useLaunchForm({
  initialDeviceId,
  onLaunched,
}: {
  /** Preselect this machine when it can launch (the Machines page's "New session"). */
  initialDeviceId?: string;
  onLaunched: (sessionId: string) => void;
}) {
  // The shared directory the machine stream keeps current: a machine that
  // connects or signs in shows up here without a poll.
  const machinesQuery = useMachineDirectory();
  // What the reader picked. Unset means "the server's default".
  const [target, setTarget] = useState<{ deviceId: string; provider: string } | null>(null);
  // The agent they want, kept across a machine that cannot run it, so
  // cinder -> cube -> cinder never loses the choice.
  const [wantedProvider, setWantedProvider] = useState("");
  // Per agent, so switching agents back and forth keeps each one's choice.
  // An empty model is a choice too: the CLI's own default.
  const [pickedModels, setPickedModels] = useState<Record<string, ModelChoice>>({});
  // The recommendation a draft started on, kept while the draft lasts.
  const [heldModel, setHeldModel] = useState<(ModelChoice & { provider: string }) | null>(null);
  const [pickedCwd, setPickedCwd] = useState<string | null>(null);
  // The folder the last machine was on, to find the same checkout on this one.
  const [previousFolder, setPreviousFolder] = useState<{ path: string; repo: string | null } | null>(null);
  const [prompt, setPrompt] = useState<string>("");
  const [workspaceSearch, setWorkspaceSearch] = useState<string>("");
  const [displayName, setDisplayName] = useState<string>("");
  const queryClient = useQueryClient();
  const [submitLabel, setSubmitLabel] = useState<string | null>(null);
  const submitting = submitLabel !== null;
  const [error, setError] = useState<string | null>(null);
  const [firstInputFailure, setFirstInputFailure] = useState<FirstInputFailure | null>(null);
  const inFlight = useRef(false);
  const attempt = useRef<LaunchAttempt | null>(null);
  const attachments = useComposerAttachments();

  const machines = useMemo(() => machinesQuery.data?.machines ?? [], [machinesQuery.data]);
  const launchable = useMemo(() => machines.filter(machineCanLaunch), [machines]);
  const unavailable = useMemo(() => machines.filter((machine) => !machineCanLaunch(machine)), [machines]);

  const defaultMachine =
    launchable.find((m) => m.device_id === initialDeviceId) ??
    launchable.find((m) => m.launch.is_default) ??
    launchable.at(0);
  const deviceId = target?.deviceId ?? defaultMachine?.device_id ?? "";
  const provider = target?.provider ?? defaultMachine?.launch.default_provider ?? "";
  const selectedMachine = launchable.find((m) => m.device_id === deviceId);

  const workspacesQuery = useQuery({
    queryKey: ["launch-workspaces", deviceId],
    queryFn: () => fetchWorkspaceSuggestions(deviceId, { limit: WORKSPACE_LIMIT }),
    enabled: !!deviceId,
    refetchOnMount: "always",
    staleTime: 15_000,
  });
  const workspaces = useMemo(() => workspacesQuery.data?.workspaces ?? [], [workspacesQuery.data]);
  // Folders only another machine has. Picking one starts the session there.
  const elsewhere = useMemo(
    () => (workspacesQuery.data?.elsewhere ?? []).filter((w) => launchable.some((m) => m.device_id === w.device_id)),
    [workspacesQuery.data, launchable],
  );
  // The picker's own query, so the two share one fetch.
  const modelsQuery = useMachineModels(deviceId || null, provider);
  const picked = pickedModels[provider];
  const chosen =
    picked && choiceHolds(picked, deviceId, modelsQuery.data)
      ? picked
      : heldModel?.deviceId === deviceId && heldModel.provider === provider
        ? heldModel
        : null;
  const model = chosen ? chosen.model : (modelsQuery.data?.recommended_model ?? "");
  const effort = chosen ? chosen.effort : (modelsQuery.data?.recommended_effort ?? null);
  const modelSettled = chosen !== null || modelsQuery.settled;
  const pickModel = useCallback(
    (change: { model: string } | { effort: string | null }) =>
      setPickedModels((prev) => {
        // The picker sets a model and its effort one after the other.
        const base = prev[provider]?.deviceId === deviceId ? prev[provider] : { deviceId, model, effort };
        return { ...prev, [provider]: { ...base, ...change } };
      }),
    [provider, deviceId, model, effort],
  );
  const setModel = useCallback((next: string) => pickModel({ model: next }), [pickModel]);
  const setEffort = useCallback((next: string | null) => pickModel({ effort: next }), [pickModel]);

  // The server lists the machine's home first, so home needs no wait for the list.
  const startFolder = previousFolder
    ? matchingWorkspace(workspaces, previousFolder)
    : (workspaces.at(0)?.path ?? HOME_FOLDER);
  const cwd = pickedCwd ?? startFolder ?? "";
  const pendingPath = previousFolder && !cwd ? previousFolder.path : "";

  const canSubmit =
    !submitting &&
    !attachments.isCompressing &&
    !firstInputFailure &&
    !!deviceId &&
    !!provider &&
    !!cwd.trim() &&
    modelSettled &&
    !!selectedMachine?.launch.providers.some((option) => option.provider === provider);

  // Say so when the usual machine cannot start a session and this one stands in.
  const usualId = deviceId === initialDeviceId ? null : selectedMachine?.launch.instead_of;
  const usual = usualId ? machines.find((m) => m.device_id === usualId) : undefined;
  const standInNote =
    usual && selectedMachine
      ? `${usual.machine_name} ${usual.online ? "can't start sessions right now" : "is offline"}, using ${selectedMachine.machine_name}.`
      : null;

  const [filteredWorkspaces, filteredElsewhere] = useMemo(() => {
    const q = workspaceSearch.trim().toLowerCase();
    const matches = (w: Workspace) =>
      [w.path, w.label, w.git_branch, w.git_repo].some((field) => field?.toLowerCase().includes(q));
    return [workspaces.filter(matches), elsewhere.filter(matches)];
  }, [workspaces, elsewhere, workspaceSearch]);

  // Once a draft exists its machine, agent, folder and model hold still: a
  // machine reconnecting, or a launch from the phone, must not retarget it. An agent
  // that signs out stays too (Start waits and ProviderSignInList says why).
  const drafting = Boolean(
    prompt || displayName || pickedCwd !== null || attachments.attachments.length || attachments.isCompressing ||
      Object.keys(pickedModels).length,
  );
  useEffect(() => {
    if (!drafting) return;
    if (!target && deviceId && provider) setTarget({ deviceId, provider });
    if (pickedCwd === null && cwd) setPickedCwd(cwd);
    if (!chosen && modelSettled) setHeldModel({ deviceId, provider, model, effort });
  }, [drafting, target, deviceId, provider, pickedCwd, cwd, chosen, modelSettled, model, effort]);

  // After a first message failed, changing anything the launch sends means a
  // new launch: the started session stays reachable from the error's link.
  useEffect(() => {
    attempt.current = null;
    setFirstInputFailure(null);
  }, [prompt, deviceId, provider, model, effort, cwd, displayName, attachments.attachments]);

  const chooseMachine = useCallback(
    (machine: MachineDirectoryEntry) => {
      if (machine.device_id === deviceId) return;
      const offered = launchProvidersForMachine(machine);
      const kept = [wantedProvider, provider].find((name) => name && offered.includes(name));
      setTarget({ deviceId: machine.device_id, provider: kept ?? machine.launch.default_provider ?? "" });
      setWantedProvider((wanted) => wanted || provider);
      if (cwd.trim()) {
        setPreviousFolder({ path: cwd, repo: normalizeGitRepo(workspaces.find((w) => w.path === cwd)?.git_repo) });
      }
      setPickedCwd(null);
      setWorkspaceSearch("");
      setError(null);
    },
    [cwd, deviceId, provider, wantedProvider, workspaces],
  );

  const chooseProvider = useCallback(
    (next: string) => {
      setWantedProvider(next);
      setTarget({ deviceId, provider: next });
      setError(null);
    },
    [deviceId],
  );

  const chooseWorkspace = useCallback((path: string) => {
    setPreviousFolder(null);
    setPickedCwd(path);
    setError(null);
  }, []);

  const chooseElsewhere = useCallback(
    (workspace: Workspace) => {
      const machine = launchable.find((m) => m.device_id === workspace.device_id);
      if (!machine) return;
      chooseMachine(machine);
      chooseWorkspace(workspace.path);
    },
    [launchable, chooseMachine, chooseWorkspace],
  );

  const submit = useCallback(async () => {
    if ((!canSubmit && !firstInputFailure) || inFlight.current) return;
    inFlight.current = true;
    // A retry must send what this attempt sent, whatever the server would
    // recommend by then.
    setTarget({ deviceId, provider });
    if (!chosen) setHeldModel({ deviceId, provider, model, effort });
    setPickedCwd(cwd);
    // Include the exact image bytes in the comparison without putting the
    // images themselves into sessionStorage.
    const files = await Promise.all(attachments.attachments.map(async ({ blob, filename }) => {
      try {
        const hash = await crypto.subtle.digest("SHA-256", await blob.arrayBuffer());
        return [filename, blob.type, Array.from(new Uint8Array(hash))];
      } catch {
        return [filename, launchUuid()];
      }
    }));
    const draft = JSON.stringify([deviceId, provider, cwd.trim(), displayName.trim(), model.trim(), effort, prompt.trim(), files]);
    const launch = (attempt.current ??= restoreLaunch(draft) ?? {
      session_id: launchUuid(), thread_id: launchUuid(), inputId: newClientRequestId(),
    });
    saveLaunch(draft, launch);
    setSubmitLabel("Starting…");
    setError(null);
    let sessionId: string;
    const journey = beginJourney("launch");
    try {
      const sendEffort = effortToSend(modelsQuery.data, provider, model, effort);
      const result = launch.started ? { session_id: launch.started } : await createConsoleSession({
        session_id: launch.session_id,
        thread_id: launch.thread_id,
        device_id: deviceId,
        provider,
        cwd: cwd.trim(),
        display_name: displayName.trim() || null,
        ...(model.trim() ? { model: model.trim() } : {}),
        ...(sendEffort ? { effort: sendEffort } : {}),
        launch_surface: "web",
      });
      sessionId = result.session_id;
      launch.started = sessionId;
      saveLaunch(draft, launch);
      journey(sessionId ? "ok" : "decode");
    } catch (err) {
      journey(failureReason(err));
      inFlight.current = false;
      setError(err instanceof ApiError ? err.message : "Launch failed");
      setSubmitLabel(null);
      return;
    }

    const text = prompt.trim();
    const images = attachments.attachments.map(({ blob, filename }) => ({ blob, filename }));
    if (text || images.length) {
      let saved = false;
      try {
        const input = {
          text,
          intent: "auto" as const,
          client_request_id: launch.inputId,
          model: model.trim() || null,
        };
        setSubmitLabel(images.length ? "Uploading…" : "Sending…");
        // The session composer recovers the same operation after navigation
        // or reload, including the original image bytes and request id.
        await persistInputOutbox(sessionId, {
          ...input, clientRequestId: launch.inputId, attachments: images,
        });
        saved = true;
        const delivery = images.length
          ? postSessionInputMultipart(sessionId, { ...input, attachments: images })
          : postSessionInput(sessionId, input);
        // Overlap the first workspace read with delivery. It can see the
        // empty session, so revalidate once both finish, even if the page
        // has already mounted. Never hold navigation up for this read.
        const workspace = agentSessionWorkspaceQueryOptions(sessionId);
        const warm = Promise.allSettled([
          queryClient.prefetchQuery(workspace),
          syncTranscript(queryClient, sessionId),
        ]);
        void Promise.allSettled([warm, delivery]).then(() => {
          void queryClient.invalidateQueries({ queryKey: workspace.queryKey });
          void syncTranscript(queryClient, sessionId);
        });
        await delivery;
      } catch {
        const receipt = saved ? await fetchSessionInput(sessionId, launch.inputId).catch(() => null) : null;
        if (!receipt || receipt.client_request_id !== launch.inputId) {
          setFirstInputFailure({
            sessionId,
            error: saved
              ? "We couldn’t confirm delivery. Retry uses the original message ID."
              : "Your browser could not save the message. It has not been sent.",
          });
          inFlight.current = false;
          setSubmitLabel(null);
          return;
        }
      }
    }
    setFirstInputFailure(null);
    attempt.current = null;
    saveLaunch(draft, null);
    inFlight.current = false;
    // This launch is now the newest evidence for the next form's defaults.
    void queryClient.invalidateQueries({ queryKey: MACHINE_DIRECTORY_QUERY_KEY });
    void queryClient.invalidateQueries({ queryKey: ["machine-models", deviceId] });
    void queryClient.invalidateQueries({ queryKey: ["launch-workspaces", deviceId] });
    attachments.clear();
    setSubmitLabel(null);
    onLaunched(sessionId);
  }, [queryClient, canSubmit, firstInputFailure, deviceId, provider, model, effort, chosen, cwd, displayName, prompt, attachments, modelsQuery.data, onLaunched]);

  return {
    machinesQuery,
    machines,
    launchable,
    unavailable,
    selectedMachine,
    standInNote,
    deviceId,
    provider,
    model,
    setModel,
    effort,
    setEffort,
    cwd,
    pendingPath,
    setCwd: chooseWorkspace,
    prompt,
    setPrompt,
    attachments,
    workspaces,
    workspacesError: workspacesQuery.isError,
    filteredWorkspaces,
    filteredElsewhere,
    workspaceSearch,
    setWorkspaceSearch,
    displayName,
    setDisplayName,
    submitting,
    submitLabel,
    error,
    firstInputFailure,
    canSubmit,
    chooseMachine,
    chooseProvider,
    chooseWorkspace,
    chooseElsewhere,
    submit,
  };
}

/**
 * Why a machine cannot take a launch: the server's machine status
 * (`server/zerg/services/machine_status.py`), the same words and hint the
 * Machines page and the iOS launch sheet show, plus the reader's own "last
 * seen" age for an offline machine.
 */
export function launchBlockedLabel(machine: MachineDirectoryEntry): string {
  if (!machine.online || machine.status.tone === "off") return lastSeenLabel(machine);
  const { label, hint } = machine.status;
  return hint ? `${label} · ${hint}` : label;
}

export function machineStatusClass(machine: MachineDirectoryEntry): string {
  if (machine.launch.blocked_by === "control_down") return "is-offline";
  if (machine.launch.blocked_by === "auth_failed" || machine.launch.blocked_by === "runtime_unreachable") return "is-repair";
  return "is-warning";
}

export function compactPath(path: string): string {
  return path.replace(/^\/(?:Users|home)\/[^/]+/, "~");
}

// The chip is narrow and a cut-off path hides the part that tells two
// directories in one repo apart, so long paths keep their last two segments.
export function workspaceTitle(cwd: string): string {
  if (!cwd) return "Choose a workspace";
  const path = compactPath(cwd);
  if (path === HOME_FOLDER) return "Home";
  if (path.length <= 24) return path;
  const tail = path.split("/").filter(Boolean).slice(-2).join("/");
  return `…/${tail}`;
}

// Rows in the workspace menu have more width than the chip, so keep ~/… paths
// verbatim unless they are deep enough that right-truncation would hide the
// folder name at the end.
export function workspaceRowTitle(label: string): string {
  const path = compactPath(label);
  if (path.length <= 34) return path;
  const segments = path.split("/").filter(Boolean);
  if (segments.length <= 2) return path;
  return `…/${segments.slice(-2).join("/")}`;
}

/** "g55 · main" from the most recent session's git facts, or null outside git. */
export function workspaceGitLabel(workspace: { git_repo?: string | null; git_branch?: string | null }): string | null {
  const repo = workspace.git_repo?.trim().replace(/\/+$/, "").replace(/\.git$/, "").split(/[/:]/).at(-1);
  if (!repo) return null;
  return workspace.git_branch ? `${repo} · ${workspace.git_branch}` : repo;
}
