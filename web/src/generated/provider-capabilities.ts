// GENERATED FILE - DO NOT EDIT.
// Source: server/zerg/config/managed_provider_contracts.json
//         config/native_device_entrypoints.json
// Regenerate: make generate-provider-capabilities
//
// Only fields the provider contract can answer live here. Marketing name,
// archive visibility, hooks support and telemetry quality have no contract
// counterpart and remain hand-maintained in ../shared/lib/providers.ts.

export type GeneratedProviderId = "antigravity" | "claude" | "codex" | "cursor" | "omp" | "opencode" | "pi";

export type GeneratedProviderCapabilities = {
  readonly id: GeneratedProviderId;
  readonly search: boolean;
  readonly launchAndSend: boolean;
  readonly interrupt: boolean;
  readonly steerMidTurn: boolean;
  readonly resume: boolean;
  readonly cloudSessionStart: "live" | "none";
  readonly nativeLaunchCommand: string | null;
  readonly slashCommands: GeneratedSlashCommands;
};

/** How the app sends a slash command to the provider (schemas/managed_providers.yml slash_commands). */
export type GeneratedSlashCommands = {
  readonly helm: "run" | "refuse";
  readonly console: "run" | "refuse";
  readonly refuseReason: string | null;
  /** Commands that open a picker when sent with no argument, so the app refuses them bare. */
  readonly pickers: readonly string[];
  /** Modes whose input the provider reads for a leading slash itself. */
  readonly readsLeadingSlash: readonly ("helm" | "console")[];
  /** How the app learns the provider ran a command: its reply to the send, its transcript, or not at all. */
  readonly confirmation: "provider_reply" | "transcript" | "none";
};

export const GENERATED_PROVIDER_CAPABILITIES: Record<GeneratedProviderId, GeneratedProviderCapabilities> = {
  antigravity: {
    id: "antigravity",
    search: true,
    launchAndSend: true,
    interrupt: true,
    steerMidTurn: true,
    resume: true,
    cloudSessionStart: "live",
    nativeLaunchCommand: "longhouse antigravity",
    slashCommands: {"helm": "run", "console": "run", "refuseReason": null, "pickers": ["agents", "artifact", "config", "diff", "feedback", "keybindings", "mcp", "model", "permissions", "plugin", "resume", "settings", "statusline", "tasks", "voice"], "readsLeadingSlash": ["console", "helm"], "confirmation": "transcript"},
  },
  claude: {
    id: "claude",
    search: true,
    launchAndSend: true,
    interrupt: true,
    steerMidTurn: true,
    resume: true,
    cloudSessionStart: "live",
    nativeLaunchCommand: "longhouse claude",
    slashCommands: {"helm": "run", "console": "run", "refuseReason": null, "pickers": ["agents", "allowed-tools", "bashes", "checkpoint", "config", "continue", "diff", "doctor", "export", "help", "hooks", "ide", "keybindings", "login", "mcp", "memory", "model", "output-style", "permissions", "plugin", "plugins", "privacy-settings", "resume", "rewind", "sandbox", "settings", "skills", "status", "tasks", "terminal-setup", "theme", "tui", "upgrade", "usage", "workflows"], "readsLeadingSlash": [], "confirmation": "provider_reply"},
  },
  codex: {
    id: "codex",
    search: true,
    launchAndSend: true,
    interrupt: true,
    steerMidTurn: true,
    resume: true,
    cloudSessionStart: "live",
    nativeLaunchCommand: "longhouse codex",
    slashCommands: {"helm": "run", "console": "run", "refuseReason": null, "pickers": ["agents", "approvals", "approve", "config", "daybreak", "experimental", "fast", "hooks", "keymap", "model", "permissions", "personality", "pets", "presets", "resume", "review", "setup-default-sandbox", "skills", "statusline", "subagents", "theme", "title", "tui"], "readsLeadingSlash": [], "confirmation": "provider_reply"},
  },
  cursor: {
    id: "cursor",
    search: true,
    launchAndSend: true,
    interrupt: true,
    steerMidTurn: true,
    resume: true,
    cloudSessionStart: "live",
    nativeLaunchCommand: "longhouse cursor",
    slashCommands: {"helm": "run", "console": "refuse", "refuseReason": "Cursor's headless mode (cursor-agent --print), which Longhouse Console sessions run, has no slash commands", "pickers": ["config", "copy", "feedback", "help", "mcp", "model", "plugin", "resume", "rewind", "sandbox"], "readsLeadingSlash": ["helm"], "confirmation": "none"},
  },
  omp: {
    id: "omp",
    search: true,
    launchAndSend: true,
    interrupt: true,
    steerMidTurn: true,
    resume: true,
    cloudSessionStart: "live",
    nativeLaunchCommand: "longhouse omp",
    slashCommands: {"helm": "refuse", "console": "run", "refuseReason": "OMP gives extensions no way to run a command as typed, so Longhouse cannot run one in an OMP terminal session", "pickers": ["agents", "context", "copy", "debug", "extensions", "git", "guided-goal", "hotkeys", "hub", "local", "model", "open", "plan-review", "record", "resume", "settings", "stats", "trace", "tree"], "readsLeadingSlash": ["console"], "confirmation": "provider_reply"},
  },
  opencode: {
    id: "opencode",
    search: true,
    launchAndSend: true,
    interrupt: true,
    steerMidTurn: true,
    resume: true,
    cloudSessionStart: "live",
    nativeLaunchCommand: "longhouse opencode",
    slashCommands: {"helm": "run", "console": "run", "refuseReason": null, "pickers": ["agents", "connect", "continue", "editor", "export", "help", "mcps", "models", "move", "org", "orgs", "rename", "resume", "sessions", "skills", "status", "switch-org", "themes", "timeline", "variants"], "readsLeadingSlash": [], "confirmation": "provider_reply"},
  },
  pi: {
    id: "pi",
    search: true,
    launchAndSend: true,
    interrupt: true,
    steerMidTurn: true,
    resume: true,
    cloudSessionStart: "live",
    nativeLaunchCommand: "longhouse pi",
    slashCommands: {"helm": "run", "console": "run", "refuseReason": null, "pickers": ["fork", "login", "model", "resume", "scoped-models", "settings", "thinking", "tree", "trust"], "readsLeadingSlash": ["console"], "confirmation": "provider_reply"},
  },
};
