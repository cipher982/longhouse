import { buildUrl, request } from "./base";
import { connectEventStream, parseStreamEventData } from "./agents";
import type { components } from "@/generated/openapi-types";

export type MachineDirectoryEntry = components["schemas"]["MachineDirectoryEntry"];
export type MachineDirectoryResponse = components["schemas"]["MachineDirectoryResponse"];

export async function listMachines(): Promise<MachineDirectoryResponse> {
  return request<MachineDirectoryResponse>("/timeline/machines");
}

/**
 * Subscribe to the pushed machine directory. Each `machines` event is the
 * whole `listMachines` body: a snapshot on every (re)connect, then one per
 * change (a machine connecting, dropping, or changing launch readiness).
 */
export function connectMachineDirectoryStream(
  onDirectory: (directory: MachineDirectoryResponse) => void,
): () => void {
  return connectEventStream(buildUrl("/timeline/machines/stream"), (eventSource) => {
    eventSource.addEventListener("machines", (event: MessageEvent) => {
      const directory = parseStreamEventData<MachineDirectoryResponse>(event);
      if (directory && Array.isArray(directory.machines)) onDirectory(directory);
    });
  });
}

export type MachinesSummaryResponse = components["schemas"]["MachinesSummaryResponse"];
export type MachineSummary = components["schemas"]["MachineSummary"];
export type MachineActivity = components["schemas"]["MachineActivity"];
export type MachineSessionBrief = components["schemas"]["MachineSessionBrief"];
export type MachineSync = components["schemas"]["MachineSync"];

/** Directory, activity and sync per machine; days bucket in the browser's local calendar. */
export async function listMachineSummaries(days = 14): Promise<MachinesSummaryResponse> {
  const params = new URLSearchParams({
    days: String(days),
    utc_offset_minutes: String(-new Date().getTimezoneOffset()),
    timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
  });
  return request<MachinesSummaryResponse>(`/timeline/machines/summary?${params.toString()}`);
}

export type ImportStatusResponse = components["schemas"]["ImportStatusResponse"];
export type MachineImportStatus = components["schemas"]["MachineImportStatus"];
export type ImportIndexing = components["schemas"]["ImportIndexing"];

/** Each machine's history import: sessions found and shipped, rate, ETA, and what is still being indexed. */
export async function getImportStatus(): Promise<ImportStatusResponse> {
  return request<ImportStatusResponse>("/timeline/machines/import-status");
}

export type WorkspaceSuggestion = {
  path: string;
  label: string;
  git_repo: string | null;
  git_branch: string | null;
  score: number;
  last_used_at: string | null;
  session_count: number;
  device_id?: string | null;
};

export type WorkspaceSuggestionsResponse = {
  device_id: string;
  /** Folders a session can start in on this machine, its home first. */
  workspaces: WorkspaceSuggestion[];
  /** Folders this machine lacks; each row's `device_id` is a connected machine that has it. */
  elsewhere?: WorkspaceSuggestion[];
};

export async function fetchWorkspaceSuggestions(
  deviceId: string,
  opts: { limit?: number } = {},
): Promise<WorkspaceSuggestionsResponse> {
  const params = new URLSearchParams();
  if (opts.limit) params.set("limit", String(opts.limit));
  const qs = params.toString();
  return request<WorkspaceSuggestionsResponse>(
    `/timeline/machines/${encodeURIComponent(deviceId)}/workspaces${qs ? `?${qs}` : ""}`,
  );
}

/**
 * One pickable model. `machine` rows are what the provider CLI on that machine
 * lists from its own files or live catalog; `history` rows are models Longhouse
 * saw run.
 */
export type MachineModel = {
  model: string;
  /** The provider's own display name, else a short form of the id ("opus 5.5"). */
  label: string;
  source: "machine" | "history";
  /** Machine that listed or last ran it; a `history` row may name another machine. */
  device_id: string;
  last_used_at: string | null;
  /** Upstream LLM/billing route when disambiguating (e.g. "bedrock", "cursor", "openrouter"). */
  upstream_provider?: string | null;
  /** Ordered reasoning effort levels supported by this model. */
  efforts?: string[];
  /** Default reasoning effort level for this model when known. */
  default_effort?: string | null;
  /** For harnesses with effort baked into model ids (Cursor, Antigravity), maps effort level to wire model id. */
  effort_variants?: Record<string, string> | null;
  /** Provider curation tier: primary, legacy, or deprecated. */
  tier?: "primary" | "legacy" | "deprecated" | null;
  /** Short provider description when supplied. */
  description?: string | null;
  /** Minimum provider CLI version required for this model when reported. */
  min_cli_version?: string | null;
  /** True when the installed CLI on device_id is older than min_cli_version. */
  update_required?: boolean;
  /** True when this model recently appeared in the live catalog and has not been used yet. */
  is_new?: boolean;
  /** True when the user pinned this model to their favorites for this provider. */
  pinned?: boolean;
};

/** What the CLI runs when Longhouse sends no model. `model` is null when the CLI names it in a form it does not take back as an id. */
export type MachineModelDefault = {
  model: string | null;
  label: string;
  upstream_provider?: string | null;
  effort?: string | null;
};

/** One provider's picker rows on one machine. */
export type MachineProviderModels = {
  provider: string;
  multi_provider?: boolean;
  default: MachineModelDefault | null;
  default_efforts?: string[];
  default_effort?: string | null;
  cli_version?: string | null;
  catalog_fetched_at?: string | null;
  supports_refresh?: boolean;
  supports_probe?: boolean;
  /** The model a new session starts on; null leaves it to the CLI (`default`). */
  recommended_model?: string | null;
  recommended_effort?: string | null;
  pinned_models?: string[];
  models: MachineModel[];
};

/** Every provider's rows for one machine: one read serves the whole picker. */
export type MachineModelsResponse = {
  device_id: string;
  providers: MachineProviderModels[];
};

export type MachineModelsRefreshError = {
  provider: string;
  message: string;
};

export type MachineModelsRefreshResponse = MachineModelsResponse & {
  refreshed_providers?: string[];
  newly_discovered?: string[];
  errors?: MachineModelsRefreshError[];
};

export type MachineModelProbeStatus =
  | "verified"
  | "rejected"
  | "update_required"
  | "auth_required"
  | "quota_exceeded"
  | "unsupported"
  | "error";

export type MachineModelProbeResponse = {
  ok: boolean;
  status: MachineModelProbeStatus;
  latency_ms: number;
  resolved_model?: string | null;
  message: string;
  detail?: string | null;
  suggested_models: string[];
};

export type ModelPreferencesUpdateRequest = {
  provider: string;
  pinned: string[];
};

export type ModelPreferencesUpdateResponse = {
  provider: string;
  pinned: string[];
};

export async function fetchMachineModels(deviceId: string): Promise<MachineModelsResponse> {
  return request<MachineModelsResponse>(`/timeline/machines/${encodeURIComponent(deviceId)}/models`);
}

export async function refreshMachineModels(
  deviceId: string,
  opts: { provider?: string | null; force?: boolean } = {},
): Promise<MachineModelsRefreshResponse> {
  return request<MachineModelsRefreshResponse>(
    `/timeline/machines/${encodeURIComponent(deviceId)}/models/refresh`,
    {
      method: "POST",
      body: JSON.stringify({
        provider: opts.provider ?? null,
        force: opts.force ?? true,
      }),
    },
  );
}

export async function probeMachineModel(
  deviceId: string,
  body: { provider: string; model: string; effort?: string | null },
): Promise<MachineModelProbeResponse> {
  return request<MachineModelProbeResponse>(
    `/timeline/machines/${encodeURIComponent(deviceId)}/models/probe`,
    {
      method: "POST",
      body: JSON.stringify(body),
    },
  );
}

export async function updateModelPreferences(
  body: ModelPreferencesUpdateRequest,
): Promise<ModelPreferencesUpdateResponse> {
  return request<ModelPreferencesUpdateResponse>("/timeline/model-preferences", {
    method: "PUT",
    body: JSON.stringify(body),
  });
}

export type LaunchState =
  | "launching"
  | "live"
  | "launching_unknown"
  | "launch_failed"
  | "launch_orphaned";

export type ExecutionLifetime = "one_shot" | "live_control";

export type RemoteLaunchErrorCode =
  | "invalid_request"
  | "device_not_enrolled"
  | "provider_unsupported"
  | "cwd_not_allowed"
  | "cwd_not_found"
  | "machine_offline"
  | "provider_launch_failed"
  | "transcript_not_found"
  | "launch_timeout";

export type ConsoleSessionCreateRequest = {
  session_id?: string;
  thread_id?: string;
  device_id: string;
  provider: string;
  cwd: string;
  project?: string | null;
  display_name?: string | null;
  model?: string | null;
  /** Reasoning effort; omitted, the server uses the agent's default. */
  effort?: string | null;
  launch_surface?: "web" | "ios" | "api";
};

export type ConsoleSessionCreateResponse = {
  session_id: string;
  thread_id: string;
  created: boolean;
};

export async function createConsoleSession(
  body: ConsoleSessionCreateRequest,
): Promise<ConsoleSessionCreateResponse> {
  return request<ConsoleSessionCreateResponse>("/sessions/console", {
    method: "POST",
    body: JSON.stringify(body),
  });
}

export type ProviderSignInStartResponse = components["schemas"]["ProviderSignInStartResponse"];

/** Start the provider's own login on a machine; returns its URL (and device code). */
export async function startProviderSignIn(deviceId: string, provider: string): Promise<ProviderSignInStartResponse> {
  return request<ProviderSignInStartResponse>(
    `/timeline/machines/${encodeURIComponent(deviceId)}/providers/${encodeURIComponent(provider)}/sign-in`,
    { method: "POST" },
  );
}

/** Paste-back flows: hand the code from the provider's page to the waiting CLI. */
export async function submitProviderSignInCode(deviceId: string, attemptId: string, code: string): Promise<void> {
  await request(`/timeline/machines/${encodeURIComponent(deviceId)}/sign-in/${encodeURIComponent(attemptId)}/code`, {
    method: "POST",
    body: JSON.stringify({ code }),
  });
}

export async function cancelProviderSignIn(deviceId: string, attemptId: string): Promise<void> {
  await request(`/timeline/machines/${encodeURIComponent(deviceId)}/sign-in/${encodeURIComponent(attemptId)}`, {
    method: "DELETE",
  });
}
