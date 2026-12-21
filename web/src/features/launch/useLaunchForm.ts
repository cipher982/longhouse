import { beginJourney, failureReason } from "../../shared/api/clientJourney";
/**
 * Starting a session: the one launch implementation. The new-session pane
 * (`NewSessionComposer`) renders it; the Timeline, the rail and the Machines
 * page all open that pane rather than keeping their own launcher.
 *
 * A Console session is created empty, so a prompt typed here (and any pasted
 * images) is sent as the session's first input right after the create returns.
 *
 * The agent starts on the server's default, the provider the owner used most
 * recently that the machine can launch. The model starts on that agent's
 * configured default when the machine named it, else the one it last ran;
 * never on a default the reader cannot see.
 */
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { agentSessionWorkspaceQueryOptions } from "@/shared/api/useAgentSessions";
import { useQuery, useQueryClient } from "@tanstack/react-query";

import {
  ApiError,
  createConsoleSession,
  fetchSessionInput,
  fetchWorkspaceSuggestions,
  postSessionInput,
  postSessionInputMultipart,
  updateModelPreferences,
  type MachineDirectoryEntry,
} from "@/shared/api/index";
import { newClientRequestId, persistInputOutbox } from "@/features/session/chat/inputOutboxStorage";
import { useMachineModels } from "./ModelPicker";
import { lastSeenLabel } from "@/features/machines/machineStatus";
import { useMachineDirectory } from "@/features/machines/useMachines";
import { useComposerAttachments } from "@/features/session/chat/useComposerAttachments";
import { CONSOLE_EFFORT_LEVELS, initialConsoleEffort, rememberConsoleEffort } from "@/shared/lib/consoleEffort";

const WORKSPACE_LIMIT = 12;
const LAST_LAUNCH_KEY = "longhouse:launch:last";
const MODELS_BY_TARGET_KEY = "longhouse:launch:modelsByTarget:v1";

type SavedTargetModel = { model: string; effort: string | null };

function readSavedTargetModels(): Record<string, SavedTargetModel> {
  try {
    const raw = window.localStorage.getItem(MODELS_BY_TARGET_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    if (!parsed || typeof parsed !== "object") return {};
    const out: Record<string, SavedTargetModel> = {};
    for (const [k, v] of Object.entries(parsed)) {
      if (v && typeof v === "object" && typeof (v as SavedTargetModel).model === "string") {
        const eff = (v as SavedTargetModel).effort;
        out[k] = {
          model: (v as SavedTargetModel).model,
          effort: typeof eff === "string" ? eff : null,
        };
      }
    }
    return out;
  } catch {
    return {};
  }
}

function writeSavedTargetModel(deviceId: string, provider: string, model: string, effort: string | null): void {
  if (!deviceId || !provider) return;
  try {
    const current = readSavedTargetModels();
    const key = `${deviceId}:${provider.toLowerCase()}`;
    if (!model.trim()) {
      delete current[key];
    } else {
      current[key] = { model: model.trim(), effort };
    }
    window.localStorage.setItem(MODELS_BY_TARGET_KEY, JSON.stringify(current));
  } catch {
    // Storage is a convenience.
  }
}

// Restore launch choices only when reopening the same machine and folder.
export interface LastLaunch {
  deviceId: string;
  cwd: string;
  selection?: { provider: string; model: string; effort: string | null };
}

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

export function readLastLaunch(): LastLaunch | null {
  try {
    const raw = window.localStorage.getItem(LAST_LAUNCH_KEY);
    if (!raw) return null;
    const value = JSON.parse(raw) as Partial<LastLaunch>;
    if (typeof value.deviceId !== "string" || !value.deviceId) return null;
    const { selection } = value;
    const valid = typeof selection?.provider === "string" && typeof selection.model === "string"
      && (selection.effort === null || typeof selection.effort === "string");
    return {
      deviceId: value.deviceId,
      cwd: typeof value.cwd === "string" ? value.cwd : "",
      selection: valid ? selection : undefined,
    };
  } catch {
    return null;
  }
}

export function writeLastLaunch(value: LastLaunch): void {
  try {
    window.localStorage.setItem(LAST_LAUNCH_KEY, JSON.stringify(value));
  } catch {
    // Storage is a convenience: a launch never fails over it.
  }
}

export function machineCanLaunch(m: MachineDirectoryEntry): boolean {
  return m.launch.providers.length > 0;
}

export function launchProvidersForMachine(m: MachineDirectoryEntry): string[] {
  return m.launch.providers.map((option) => option.provider);
}

function defaultProvider(m: MachineDirectoryEntry | undefined): string {
  if (!m) return "";
  return m.launch.default_provider ?? "";
}

function pickProvider(m: MachineDirectoryEntry, ...preferred: Array<string | undefined>): string {
  const available = launchProvidersForMachine(m);
  for (const candidate of preferred) {
    if (candidate && available.includes(candidate)) return candidate;
  }
  return defaultProvider(m);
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
  const [last] = useState(readLastLaunch);
  const [deviceId, setDeviceId] = useState<string>("");
  const [provider, setProvider] = useState<string>("");
  const [model, setModelState] = useState<string>("");
  // Models picked in this pane, per agent, so switching agents back and forth
  // keeps each one's choice. An agent not in here starts on its newest model.
  const [modelByProvider, setModelByProvider] = useState<Record<string, string>>({});
  // The effort per agent, shown before Start and sent with the launch, so the
  // session runs at exactly this level. An agent without one has no entry.
  const [effortByProvider, setEffortByProvider] = useState<Record<string, string | null>>({});
  const effort = provider
    ? Object.prototype.hasOwnProperty.call(effortByProvider, provider)
      ? effortByProvider[provider]
      : initialConsoleEffort(provider)
    : null;
  const setEffort = useCallback(
    (next: string | null) => {
      if (provider) setEffortByProvider((prev) => ({ ...prev, [provider]: next }));
    },
    [provider],
  );
  const [cwd, setCwd] = useState<string>("");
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
  const autoSelectedDeviceRef = useRef<string | null>(null);
  const [pendingPath, setPendingPath] = useState("");
  const preferredRepoRef = useRef<string | null>(null);
  // The agent the reader is on, by choice or by default. A machine that cannot
  // run it falls back to its own default, and the next machine that can run
  // it gets it back, so cinder -> cube -> cinder never loses the choice.
  const preferredProviderRef = useRef<string>("");
  // The agent whose model was filled from the recent list, so a cleared or
  // half-typed "Other model id" is never refilled under the reader.
  const autoModelProviderRef = useRef<string | null>(null);
  const attachments = useComposerAttachments();

  const setModel = useCallback(
    (next: string) => {
      setModelState(next);
      if (provider) {
        setModelByProvider((prev) => ({ ...prev, [provider]: next }));
        if (deviceId) {
          writeSavedTargetModel(deviceId, provider, next, effort);
        }
      }
    },
    [deviceId, effort, provider],
  );

  const machines = useMemo(() => machinesQuery.data?.machines ?? [], [machinesQuery.data]);
  const launchable = useMemo(() => machines.filter(machineCanLaunch), [machines]);
  const unavailable = useMemo(() => machines.filter((machine) => !machineCanLaunch(machine)), [machines]);

  const selectedMachine = launchable.find((m) => m.device_id === deviceId);
  const canSubmit =
    !submitting &&
    !attachments.isCompressing &&
    !firstInputFailure &&
    !!deviceId &&
    !!provider &&
    !!cwd.trim() &&
    !!selectedMachine?.launch.providers.some((option) => option.provider === provider);

  const workspacesQuery = useQuery({
    queryKey: ["launch-workspaces", deviceId],
    queryFn: () => fetchWorkspaceSuggestions(deviceId, { limit: WORKSPACE_LIMIT }),
    enabled: !!deviceId,
    refetchOnMount: "always",
    staleTime: 15_000,
  });
  const workspaces = useMemo(() => workspacesQuery.data?.workspaces ?? [], [workspacesQuery.data]);
  // The picker's own query, so the two share one fetch.
  const modelsQuery = useMachineModels(deviceId || null, provider);
  const filteredWorkspaces = useMemo(() => {
    const q = workspaceSearch.trim().toLowerCase();
    if (!q) return workspaces;
    return workspaces.filter(
      (w) =>
        w.path.toLowerCase().includes(q) ||
        w.label.toLowerCase().includes(q) ||
        (w.git_branch ?? "").toLowerCase().includes(q) ||
        (w.git_repo ?? "").toLowerCase().includes(q),
    );
  }, [workspaces, workspaceSearch]);

  // Start on the machine the caller named, else the last one used, else the
  // first launchable machine, with that machine's default agent; restore the
  // folder only on the same machine.
  useEffect(() => {
    if (!launchable.length || deviceId) return;
    const find = (id: string | undefined) => (id ? launchable.find((m) => m.device_id === id) : undefined);
    const machine = find(initialDeviceId) ?? find(last?.deviceId) ?? launchable[0];
    setDeviceId(machine.device_id);
    const saved = last?.deviceId === machine.device_id && last.cwd ? last.selection : undefined;
    const chosenProvider = pickProvider(machine, saved?.provider);
    if (saved && saved.provider === chosenProvider) {
      setModelState(saved.model);
      setModelByProvider({ [chosenProvider]: saved.model });
      setEffortByProvider({ [chosenProvider]: saved.effort });
    }
    preferredProviderRef.current = chosenProvider;
    setProvider(chosenProvider);
    if (last && last.deviceId === machine.device_id && last.cwd) {
      setCwd(last.cwd);
      autoSelectedDeviceRef.current = machine.device_id;
    }
  }, [launchable, deviceId, initialDeviceId, last]);

  // Fill only an empty agent; never overwrite a chosen agent on a background
  // machine-list poll (canSubmit disables Start and ProviderSignInList explains why).
  useEffect(() => {
    if (!selectedMachine || provider) return;
    const nextProvider = defaultProvider(selectedMachine);
    if (nextProvider) {
      setProvider(nextProvider);
      setModelState(modelByProvider[nextProvider] ?? "");
    }
  }, [selectedMachine, provider, modelByProvider]);

  // Resolve the starting model per (deviceId, provider):
  // 1. Server's `recommended_model` (remembered last pick -> newest live history -> pin -> non-deprecated default -> primary)
  // 2. Local per-(deviceId, provider) saved model from previous launches in this browser
  // 3. CLI default (empty model string) when the machine named one
  // 4. First history / live model row
  useEffect(() => {
    const targetKey = deviceId && provider ? `${deviceId}:${provider}` : null;
    if (!targetKey || autoModelProviderRef.current === targetKey) return;
    if (model || Object.hasOwn(modelByProvider, provider)) {
      autoModelProviderRef.current = targetKey;
      return;
    }
    if (!modelsQuery.isSuccess && !modelsQuery.isError) return;
    autoModelProviderRef.current = targetKey;
    const data = modelsQuery.data;
    const recommended = data?.recommended_model?.trim();
    if (recommended) {
      setModelState(recommended);
      if (data?.recommended_effort && !Object.prototype.hasOwnProperty.call(effortByProvider, provider)) {
        setEffortByProvider((prev) => ({ ...prev, [provider]: data.recommended_effort ?? null }));
      }
      return;
    }
    const savedLocal = readSavedTargetModels()[`${deviceId}:${provider.toLowerCase()}`];
    if (savedLocal?.model) {
      setModelState(savedLocal.model);
      if (savedLocal.effort && !Object.prototype.hasOwnProperty.call(effortByProvider, provider)) {
        setEffortByProvider((prev) => ({ ...prev, [provider]: savedLocal.effort }));
      }
      return;
    }
    if (!data || data.default) return;
    const start = data.models.find((row) => row.source === "history") ?? data.models[0];
    if (start) setModelState(start.model);
  }, [
    deviceId,
    provider,
    model,
    modelByProvider,
    effortByProvider,
    modelsQuery.isSuccess,
    modelsQuery.isError,
    modelsQuery.data,
  ]);

  // Auto-select a workspace once per machine when suggestions arrive (preferring
  // the same git_repo across a machine switch). Never fight the user clearing "Other path".
  useEffect(() => {
    if (!deviceId || workspaces.length === 0) return;
    if (autoSelectedDeviceRef.current === deviceId) return;
    autoSelectedDeviceRef.current = deviceId;
    if (cwd.trim()) return;
    const targetRepo = preferredRepoRef.current;
    if (!pendingPath) {
      setCwd(workspaces[0].path);
      return;
    }
    const sameRepo = targetRepo ? workspaces.filter(w => normalizeGitRepo(w.git_repo) === targetRepo) : [];
    const candidates = sameRepo.length ? sameRepo : workspaces.filter(w => !targetRepo || !normalizeGitRepo(w.git_repo));
    const samePath = candidates.filter(w => portablePath(w.path) === portablePath(pendingPath));
    const match = samePath.length === 1 ? samePath[0] : sameRepo.length === 1 ? sameRepo[0] : undefined;
    if (match) {
      setCwd(match.path);
      setPendingPath("");
    }
  }, [deviceId, cwd, workspaces, pendingPath]);

  // After a first message failed, changing anything the launch sends means a
  // new launch: the started session stays reachable from the error's link.
  useEffect(() => {
    attempt.current = null;
    setFirstInputFailure(null);
  }, [prompt, deviceId, provider, model, effort, cwd, displayName, attachments.attachments]);

  const chooseMachine = useCallback(
    (machine: MachineDirectoryEntry) => {
      const currentRepo = normalizeGitRepo(workspaces.find((w) => w.path === cwd)?.git_repo);
      if (machine.device_id === deviceId) return;
      if (cwd.trim()) {
        preferredRepoRef.current = currentRepo;
        setPendingPath(cwd);
      }
      autoSelectedDeviceRef.current = null;
      const nextProvider = pickProvider(machine, preferredProviderRef.current, provider);
      setDeviceId(machine.device_id);
      setProvider(nextProvider);
      if (nextProvider !== provider) {
        if (provider) setModelByProvider((prev) => ({ ...prev, [provider]: model }));
        setModelState(modelByProvider[nextProvider] ?? "");
      }
      setCwd("");
      setWorkspaceSearch("");
      setError(null);
    },
    [deviceId, cwd, model, modelByProvider, provider, workspaces],
  );

  const chooseProvider = useCallback(
    (next: string) => {
      if (provider === next) return;
      if (provider) {
        setModelByProvider((prev) => ({ ...prev, [provider]: model }));
      }
      preferredProviderRef.current = next;
      setProvider(next);
      setModelState(modelByProvider[next] ?? "");
      setError(null);
    },
    [model, modelByProvider, provider],
  );

  const chooseWorkspace = useCallback((path: string) => {
    autoSelectedDeviceRef.current = deviceId;
    setPendingPath("");
    setCwd(path);
    setError(null);
  }, [deviceId]);

  const submit = useCallback(async () => {
    if ((!canSubmit && !firstInputFailure) || inFlight.current) return;
    inFlight.current = true;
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
      const matchedModelRow = modelsQuery.data?.models.find((row) => {
        const value = model.trim().toLowerCase();
        if (!value) return false;
        if (row.model.toLowerCase() === value) return true;
        if (row.effort_variants) {
          return Object.values(row.effort_variants).some((v) => v.toLowerCase() === value);
        }
        return false;
      });
      const allowedEfforts = matchedModelRow?.effort_variants
        ? []
        : matchedModelRow?.efforts?.length
          ? matchedModelRow.efforts
          : modelsQuery.data?.default_efforts?.length
            ? modelsQuery.data.default_efforts
            : [...(CONSOLE_EFFORT_LEVELS[provider] ?? [])];
      const sendEffort = effort && allowedEfforts.includes(effort) ? effort : null;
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
      if (sendEffort) rememberConsoleEffort(provider, sendEffort);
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
        const warm = queryClient.prefetchQuery(workspace);
        void Promise.allSettled([warm, delivery]).then(() =>
          queryClient.invalidateQueries({ queryKey: workspace.queryKey }),
        );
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
    writeLastLaunch({ deviceId, cwd: cwd.trim(), selection: { provider, model: model.trim(), effort } });
    writeSavedTargetModel(deviceId, provider, model.trim(), effort);
    if (model.trim() && typeof updateModelPreferences === "function") {
      void updateModelPreferences({
        provider,
        last_selected: { device_id: deviceId, model: model.trim(), effort },
      }).catch(() => {});
    }
    attachments.clear();
    setSubmitLabel(null);
    onLaunched(sessionId);
  }, [queryClient, canSubmit, firstInputFailure, deviceId, provider, model, effort, cwd, displayName, prompt, attachments, modelsQuery.data, onLaunched]);

  return {
    machinesQuery,
    machines,
    launchable,
    unavailable,
    selectedMachine,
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
