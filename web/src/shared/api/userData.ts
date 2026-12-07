/**
 * Export and delete the signed-in user's data (`/api/user-data`).
 *
 * Deletion reports per store, not just "ok": `tiers` says which stores are
 * empty, which are not, and that backups age out on a schedule.
 */

import { request } from "./base";

export type ExportState = "queued" | "running" | "ready" | "failed" | "expired";

export interface DataExport {
  export_id: string;
  state: ExportState;
  created_at: string;
  sessions_total: number;
  sessions_done: number;
  files_written: number;
  bytes_written: number;
  finished_at: string | null;
  expires_at: string | null;
  zip_bytes: number | null;
  error: string | null;
  download_url: string | null;
}

export type TierState = "deleted" | "nothing_there" | "incomplete" | "ages_out";

export interface DeletionTier {
  name: string;
  state: TierState;
  detail: string;
}

export interface AccountDeletionResult {
  complete: boolean;
  partial: string[];
  sessions_deleted: number;
  tiers: DeletionTier[];
  exports_removed: number;
  device_tokens_revoked: number;
  workspace_removal: "requested" | "not_applicable" | "failed";
  workspace_removal_detail: string;
}

export interface SessionDeletionResult {
  session_id: string;
  already_deleted: boolean;
  complete: boolean;
  partial: string[];
  tiers: DeletionTier[];
}

export const TIER_LABELS: Record<string, string> = {
  live_catalog: "Session catalog",
  search_index: "Search index",
  object_store: "Transcript files",
  media_objects: "Images",
  archive_database: "Older archive database",
  archive_files: "Older archive files",
  backups: "Backups",
};

export function listExports(): Promise<DataExport[]> {
  return request<DataExport[]>("/user-data/exports");
}

export function startExport(): Promise<DataExport> {
  return request<DataExport>("/user-data/exports", { method: "POST" });
}

export function deleteExport(exportId: string): Promise<void> {
  return request<void>(`/user-data/exports/${encodeURIComponent(exportId)}`, { method: "DELETE" });
}

export function deleteAccount(confirmation: string): Promise<AccountDeletionResult> {
  return request<AccountDeletionResult>("/user-data/account", {
    method: "DELETE",
    body: JSON.stringify({ confirm: true, confirmation }),
  });
}

/** Permanently delete one session from every store. Answers 200 with `already_deleted` on a repeat. */
export function deleteSession(sessionId: string): Promise<SessionDeletionResult> {
  return request<SessionDeletionResult>(`/user-data/sessions/${encodeURIComponent(sessionId)}`, {
    method: "DELETE",
  });
}
