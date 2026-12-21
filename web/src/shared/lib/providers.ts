/**
 * Provider display utilities — single source of truth for provider colors,
 * icons, labels, and launch-facing capability claims.
 *
 * Colors reference CSS custom properties from app/styles/tokens.css.
 * Add new providers here when onboarding them.
 */

import { GENERATED_PROVIDER_CAPABILITIES, type GeneratedProviderId } from "@/generated/provider-capabilities";
import { lookupProviderBrand, providerDisplayName } from "@/generated/provider-brands";

// Every managed provider in the contract; the Record types below fail to
// compile when a provider is added without its presentation.
export type LaunchProviderId = GeneratedProviderId;

export type LaunchProviderSupport = {
  id: LaunchProviderId;
  marketingName: string;
  /**
   * Landing capability facts. Mirrors
   * server/zerg/config/managed_provider_contracts.json — launchAndSend folds
   * launch_local + send_input, interrupt folds interrupt + terminate.
   */
  search: boolean;
  launchAndSend: boolean;
  interrupt: boolean;
  steerMidTurn: boolean;
  resume: boolean;
  /**
   * The `longhouse <id>` command, when the native device facade actually offers
   * one. Sourced from config/native_device_entrypoints.json, NOT from the
   * contract capability flags: a provider can support launch_local while its
   * device entrypoint stays excluded, and telling a user to run a command that
   * does not exist is worse than saying nothing.
   */
  nativeLaunchCommand: string | null;
  archiveVisibility: "live";
  cloudSessionStart: "live" | "none";
  hooksSupport: "live" | "none";
  telemetryQuality: "rich" | "structured" | "basic";
};

// Presentation and provenance facts the provider contract cannot answer. The
// capability claims that it CAN answer -- launchAndSend, interrupt,
// steerMidTurn, resume, cloudSessionStart, nativeLaunchCommand -- are generated
// into ../generated/provider-capabilities.ts and merged below, because this
// table drifted from the contract twice (4402f99ea, 6432e21fa) while its own
// header claimed to mirror it.
const LAUNCH_PROVIDER_PRESENTATION: Record<LaunchProviderId, Omit<LaunchProviderSupport, "id" | "marketingName" | "launchAndSend" | "interrupt" | "steerMidTurn" | "resume" | "search" | "cloudSessionStart" | "nativeLaunchCommand">> = {
  claude: {
    archiveVisibility: "live",
    hooksSupport: "live",
    telemetryQuality: "rich",
  },
  codex: {
    archiveVisibility: "live",
    hooksSupport: "none",
    telemetryQuality: "structured",
  },
  opencode: {
    archiveVisibility: "live",
    hooksSupport: "none",
    telemetryQuality: "structured",
  },
  antigravity: {
    archiveVisibility: "live",
    hooksSupport: "none",
    telemetryQuality: "structured",
  },
  cursor: {
    archiveVisibility: "live",
    hooksSupport: "live",
    telemetryQuality: "structured",
  },
  pi: {
    archiveVisibility: "live",
    hooksSupport: "none",
    telemetryQuality: "structured",
  },
  omp: {
    archiveVisibility: "live",
    hooksSupport: "none",
    telemetryQuality: "structured",
  },
};

const LAUNCH_PROVIDER_SUPPORT: Record<LaunchProviderId, LaunchProviderSupport> = Object.fromEntries(
  (Object.keys(LAUNCH_PROVIDER_PRESENTATION) as LaunchProviderId[]).map((id) => {
    const generated = GENERATED_PROVIDER_CAPABILITIES[id];
    return [
      id,
      {
        id,
        marketingName: lookupProviderBrand(id).marketingName,
        nativeLaunchCommand: generated.nativeLaunchCommand,
        search: generated.search,
        launchAndSend: generated.launchAndSend,
        interrupt: generated.interrupt,
        steerMidTurn: generated.steerMidTurn,
        resume: generated.resume,
        cloudSessionStart: generated.cloudSessionStart,
        ...LAUNCH_PROVIDER_PRESENTATION[id],
      },
    ];
  }),
) as Record<LaunchProviderId, LaunchProviderSupport>;

/** Map deprecated provider ids to their canonical successor. */
export function canonicalProvider(provider: string): string {
  const key = provider.trim().toLowerCase();
  return key === "gemini" ? "antigravity" : key;
}

/** CSS variable for a provider's brand color. */
export function getProviderColor(provider: string): string {
  switch (canonicalProvider(provider)) {
    case "claude":
      return "var(--color-provider-claude)";
    case "codex":
      return "var(--color-provider-codex)";
    case "opencode":
      return "var(--color-provider-opencode)";
    case "antigravity":
      return "var(--color-provider-antigravity)";
    case "cursor":
      return "var(--color-provider-cursor)";
    case "pi":
      return "var(--color-provider-pi)";
    case "omp":
      return "var(--color-provider-omp)";
    case "zai":
      return "var(--color-provider-zai)";
    case "grok":
      return "var(--color-provider-grok)";
    default:
      return "var(--color-provider-default)";
  }
}

/** Human-readable label for a provider. */
export function getProviderLabel(provider: string): string {
  return providerDisplayName(provider, "Unknown");
}

/** Launch-facing provider capability contract for the currently supported CLIs. */
export function getLaunchProviderSupport(provider: string): LaunchProviderSupport | null {
  const key = canonicalProvider(provider).toLowerCase();
  return (LAUNCH_PROVIDER_SUPPORT as Record<string, LaunchProviderSupport | undefined>)[key] ?? null;
}

/** Agents Longhouse can launch, sorted by capability depth. */
export function getLaunchProviderSupportList(): LaunchProviderSupport[] {
  return [
    LAUNCH_PROVIDER_SUPPORT.claude,
    LAUNCH_PROVIDER_SUPPORT.codex,
    LAUNCH_PROVIDER_SUPPORT.cursor,
    LAUNCH_PROVIDER_SUPPORT.opencode,
    LAUNCH_PROVIDER_SUPPORT.pi,
    LAUNCH_PROVIDER_SUPPORT.omp,
    LAUNCH_PROVIDER_SUPPORT.antigravity,
  ];
}

/** What the landing page and docs say about an agent, launchable or not. */
export type SupportedProvider = Pick<
  LaunchProviderSupport,
  "marketingName" | "search" | "launchAndSend" | "interrupt" | "steerMidTurn" | "resume" | "nativeLaunchCommand"
> & { id: string };

// Agents the Machine Agent imports but Longhouse cannot launch or control. They
// have no entry in schemas/managed_providers.yml. When one gains a launch path
// it moves into that contract and leaves this list.
const SEARCH_ONLY_PROVIDER_IDS = ["grok"] as const;

/** Every agent whose sessions Longhouse syncs: the launchable ones, then the search-only ones. */
export function getSupportedProviderList(): SupportedProvider[] {
  return [
    ...getLaunchProviderSupportList(),
    ...SEARCH_ONLY_PROVIDER_IDS.map((id) => ({
      id,
      marketingName: lookupProviderBrand(id).marketingName,
      search: true,
      launchAndSend: false,
      interrupt: false,
      steerMidTurn: false,
      resume: false,
      nativeLaunchCommand: null,
    })),
  ];
}
