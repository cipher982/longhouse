import type { components } from "@/generated/openapi-types";

type Schemas = components["schemas"];

export type SessionLockInfo = Schemas["SessionLockInfo"];

export type MachineHealthItemResponse = Schemas["MachineHealthItemResponse"];
export type MachineHealthListResponse = Schemas["MachineHealthListResponse"];

export interface ContainerPolicy {
  enabled: boolean;
  default_image: string | null;
  network_enabled: boolean;
  user_id: number | null;
  memory_limit: string | null;
  cpus: string | null;
  timeout_secs: number;
  seccomp_profile: string | null;
}

export interface AvailableToolsResponse {
  builtin: string[];
  mcp: Record<string, string[]>;
}

export interface GitHubRepo {
  full_name: string;
  owner: string;
  name: string;
  private: boolean;
  default_branch: string;
  description: string | null;
  updated_at: string;
}

export interface GitHubReposResponse {
  repositories: GitHubRepo[];
  page: number;
  per_page: number;
  has_more: boolean;
}

export interface GitHubBranch {
  name: string;
  protected: boolean;
  is_default: boolean;
}

export interface GitHubBranchesResponse {
  branches: GitHubBranch[];
}
