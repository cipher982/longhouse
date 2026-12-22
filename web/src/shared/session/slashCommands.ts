/**
 * Slash command classification, composer hints, bubble/receipt copy, and goal
 * end helpers shared by the web app and the iOS transcript embed.
 *
 * Mirrors `engine/crates/longhouse-core/src/slash_input.rs` and reads the
 * generated provider contract (`GENERATED_PROVIDER_CAPABILITIES`) so UI cues
 * and engine admission never drift.
 */

import {
  GENERATED_PROVIDER_CAPABILITIES,
  type GeneratedProviderId,
  type GeneratedSlashCommands,
} from "@/generated/provider-capabilities";
import type { AgentEventItemCommand } from "@/shared/api/agents";
import type { InputCommandResponse } from "@/shared/api/sessionChat";

const COMMAND_NAME_RE = /^[A-Za-z0-9_\-:.]+$/;

export interface ParsedSlashCommand {
  kind: "command";
  /** Command name without the leading slash (`goal`, `skill:review`). */
  name: string;
  /** Leading slash plus command name (`/goal`). */
  token: string;
  /** Leading whitespace before `/name`. */
  leading: string;
  /** Everything after `/name`, trimmed. */
  args: string;
  /** Everything after `/name`, untouched (for rendering beside the chip). */
  rest: string;
}

export interface ParsedSlashLiteral {
  kind: "literal";
  /** Text with one leading slash dropped. */
  literal: string;
  /** Leading whitespace before `//`. */
  leading: string;
}

export type ClassifiedOwnerText =
  | { kind: "text" }
  | ParsedSlashLiteral
  | ParsedSlashCommand;

/**
 * Classify user input identically to `longhouse_core::slash_input::classify`.
 * `/tmp/x is broken` is text, `//goal` is a literal, `/goal foo` is a command.
 */
export function classifyOwnerText(text: string): ClassifiedOwnerText {
  const trimmed = text.trimStart();
  const leading = text.slice(0, text.length - trimmed.length);
  if (!trimmed.startsWith("/")) {
    return { kind: "text" };
  }
  const afterSlash = trimmed.slice(1);
  if (afterSlash.startsWith("/")) {
    return { kind: "literal", literal: afterSlash, leading };
  }
  const wsIndex = afterSlash.search(/\s/);
  const name = wsIndex < 0 ? afterSlash : afterSlash.slice(0, wsIndex);
  if (!name || !COMMAND_NAME_RE.test(name)) {
    return { kind: "text" };
  }
  const rest = wsIndex < 0 ? "" : afterSlash.slice(wsIndex);
  return {
    kind: "command",
    name,
    token: `/${name}`,
    leading,
    args: rest.trim(),
    rest,
  };
}

const PROVIDER_DISPLAY_NAMES: Record<string, string> = {
  antigravity: "Antigravity",
  claude: "Claude",
  codex: "Codex",
  cursor: "Cursor",
  omp: "OMP",
  opencode: "OpenCode",
  pi: "Pi",
};

export function slashProviderLabel(provider: string | null | undefined): string {
  const key = (provider ?? "").trim().toLowerCase();
  return PROVIDER_DISPLAY_NAMES[key] ?? (provider?.trim() || "the agent");
}

export function getProviderSlashPolicy(
  provider: string | null | undefined,
): GeneratedSlashCommands | null {
  const key = (provider ?? "").trim().toLowerCase() as GeneratedProviderId;
  return GENERATED_PROVIDER_CAPABILITIES[key]?.slashCommands ?? null;
}

function indefiniteArticle(word: string): "a" | "an" {
  return /^[aeiou]/i.test(word) ? "an" : "a";
}

export interface ComposerSlashHint {
  kind: "command" | "literal";
  /** Leading token to tint in the composer (`/goal` or `//goal`). */
  token: string;
  leading: string;
  /** True when the engine would refuse this send as written. */
  refused: boolean;
  /** Plain one-line guidance under the composer input. */
  message: string;
  /** Optional escape tip (e.g. `Start with // to send it as text.`). */
  escapeTip?: string | null;
}

/**
 * Evaluate what the engine will do with the current composer draft.
 * Never blocks Send on its own; the engine remains the admission authority.
 */
export function evaluateComposerSlash({
  provider,
  mode,
  text,
  attachmentCount,
}: {
  provider: string | null | undefined;
  mode: "helm" | "console" | string | null | undefined;
  text: string;
  attachmentCount: number;
}): ComposerSlashHint | null {
  const classified = classifyOwnerText(text);
  if (classified.kind === "text") return null;

  const policy = getProviderSlashPolicy(provider);
  const label = slashProviderLabel(provider);
  const normalizedMode = mode === "helm" || mode === "console" ? mode : null;
  const readsLeadingSlash =
    normalizedMode !== null &&
    Boolean(policy?.readsLeadingSlash.includes(normalizedMode));

  if (classified.kind === "literal") {
    const inner = classifyOwnerText(classified.literal);
    if (inner.kind === "command" && readsLeadingSlash) {
      return {
        kind: "literal",
        token: `/${inner.token}`,
        leading: classified.leading,
        refused: true,
        message: `${label} reads a message starting with ${inner.token} as a command, so //${inner.name} cannot reach the model as text here. Reword it without a leading slash.`,
      };
    }
    return {
      kind: "literal",
      token: "//",
      leading: classified.leading,
      refused: false,
      message: "Sends as plain text (one leading slash is dropped).",
    };
  }

  // Command
  const modeAction =
    normalizedMode === "helm"
      ? policy?.helm
      : normalizedMode === "console"
        ? policy?.console
        : null;
  if (modeAction === "refuse") {
    const why =
      policy?.refuseReason || `${label} cannot run commands sent from the app`;
    return {
      kind: "command",
      token: classified.token,
      leading: classified.leading,
      refused: true,
      message: `${classified.token} won't be sent: ${why}. Run it in the terminal, or start with // to send it as text.`,
    };
  }
  if (!classified.args && policy?.pickers.includes(classified.name)) {
    return {
      kind: "command",
      token: classified.token,
      leading: classified.leading,
      refused: true,
      message: `${classified.token} opens a picker nobody can answer from here. Add a choice (${classified.token} <choice>) or run it in the terminal.`,
    };
  }
  if (attachmentCount > 0) {
    return {
      kind: "command",
      token: classified.token,
      leading: classified.leading,
      refused: true,
      message: `${classified.token} cannot carry attachments. Send the command on its own, then attach images in a message.`,
    };
  }

  const article = indefiniteArticle(label);
  return {
    kind: "command",
    token: classified.token,
    leading: classified.leading,
    refused: false,
    message: `Sends ${classified.token} as ${article} ${label} command.`,
    escapeTip: readsLeadingSlash
      ? null
      : "Start with // to send it as text.",
  };
}

export type CommandReceiptTone = "wait" | "ok" | "warn" | "bad";

export interface CommandPopoverInfo {
  title: string;
  description: string | null;
  source: string;
}

export interface CommandReceiptPresentation {
  name: string;
  token: string;
  /** Remaining text after the command token, with a single leading space stripped. */
  bodyAfterToken: string;
  tone: CommandReceiptTone;
  spinner: boolean;
  dot: boolean;
  /** Receipt line replacing "via Longhouse". Null when nothing extra should be claimed. */
  label: string | null;
  /** Hover/tap explanation card. */
  popover: CommandPopoverInfo | null;
}

function formatClock(iso: string | null | undefined): string | null {
  if (!iso) return null;
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return null;
  return date.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
}

/**
 * Build the chip, receipt line, and hover/tap card for a user message row.
 * Returns null for ordinary text and `//` literals.
 */
export function describeCommandReceipt({
  text,
  provider,
  itemCommand,
  sendState,
  sendDetail,
  sendCommandReply,
  isLonghouseAuthored,
  timestamp,
}: {
  text: string;
  provider: string | null | undefined;
  itemCommand?: AgentEventItemCommand | null;
  sendState?:
    | "sending"
    | "saved"
    | "follow-up"
    | "waiting"
    | "steering"
    | "unread"
    | "offline"
    | "delivered"
    | "unconfirmed"
    | "failed"
    | null;
  sendDetail?: string | null;
  sendCommandReply?: InputCommandResponse | null;
  isLonghouseAuthored?: boolean;
  timestamp?: string | null;
}): CommandReceiptPresentation | null {
  const classified = classifyOwnerText(text);
  const name = itemCommand?.name ?? sendCommandReply?.name ?? (classified.kind === "command" ? classified.name : null);
  if (!name) return null;

  // Only render a slash-command chip when the text actually starts with a slash
  // command (not `//`) OR the provider explicitly tagged the row as a command.
  if (classified.kind !== "command" && !itemCommand && !sendCommandReply) {
    return null;
  }

  const token = `/${name}`;
  const bodyAfterToken =
    classified.kind === "command"
      ? classified.rest.replace(/^[ \t]/, "")
      : text;

  const labelName = slashProviderLabel(provider);
  const policy = getProviderSlashPolicy(provider);
  const confirmation = policy?.confirmation ?? "none";
  const clock = formatClock(timestamp);
  const clockSuffix = clock ? ` · ${clock}` : "";

  // 1. Live outbox send states (before transcript echo replaces the row).
  if (sendState) {
    if (sendState === "sending" || sendState === "saved") {
      return {
        name,
        token,
        bodyAfterToken,
        tone: "wait",
        spinner: true,
        dot: false,
        label: `Sending ${token}`,
        popover: null,
      };
    }
    if (
      sendState === "follow-up" ||
      sendState === "waiting" ||
      sendState === "steering" ||
      sendState === "offline"
    ) {
      return {
        name,
        token,
        bodyAfterToken,
        tone: "wait",
        spinner: false,
        dot: true,
        label: sendState === "steering" ? `Steering ${token}` : `Queued ${token}`,
        popover: null,
      };
    }
    if (sendState === "failed") {
      return {
        name,
        token,
        bodyAfterToken,
        tone: "bad",
        spinner: false,
        dot: false,
        label: sendDetail ? `✕ ${sendDetail}` : `✕ ${token} was not sent`,
        popover: null,
      };
    }
    if (sendState === "unconfirmed") {
      return {
        name,
        token,
        bodyAfterToken,
        tone: "wait",
        spinner: false,
        dot: true,
        label: sendDetail ? `No answer from your machine: ${sendDetail}` : "No answer from your machine",
        popover: null,
      };
    }
    // Delivered outbox row (echo not yet in transcript).
    if (sendCommandReply?.ran) {
      return {
        name,
        token,
        bodyAfterToken,
        tone: "ok",
        spinner: false,
        dot: false,
        label: `✓ ${labelName} ran ${token}`,
        popover: {
          title: `${labelName} ${token}`,
          description:
            sendCommandReply.turn_started === false
              ? "Ran without starting a new model turn."
              : sendCommandReply.turn_started === true
                ? "Ran and started a model turn."
                : null,
          source: `Confirmed by ${labelName}'s reply${clockSuffix}`,
        },
      };
    }
    if (confirmation === "transcript") {
      return {
        name,
        token,
        bodyAfterToken,
        tone: "wait",
        spinner: false,
        dot: true,
        label: `Typed into ${labelName} · waiting for it to confirm`,
        popover: {
          title: `${labelName} ${token}`,
          description: null,
          source: `Delivered to ${labelName}; waiting for its session log to confirm${clockSuffix}`,
        },
      };
    }
    if (confirmation === "none") {
      return {
        name,
        token,
        bodyAfterToken,
        tone: "wait",
        spinner: false,
        dot: false,
        label: `Typed into ${labelName} · ${labelName} doesn't confirm commands`,
        popover: {
          title: `${labelName} ${token}`,
          description: null,
          source: `Typed into ${labelName}; ${labelName} does not report whether a command ran${clockSuffix}`,
        },
      };
    }
    // Delivered, and this page holds no reply: the provider answered
    // whoever delivered it (the queue once a turn ended, a Console turn, an
    // earlier page), so no reply is still coming. A command the provider
    // refused fails its send instead, so delivered is as far as this goes.
    return {
      name,
      token,
      bodyAfterToken,
      tone: "ok",
      spinner: false,
      dot: false,
      label: `✓ Sent ${token} to ${labelName}`,
      popover: {
        title: `${labelName} ${token}`,
        description: null,
        source: `Delivered to ${labelName}${clockSuffix}`,
      },
    };
  }

  // 2. Transcript row: provider's own log says it ran or passed it as text.
  if (itemCommand) {
    if (itemCommand.recognized === false) {
      return {
        name,
        token,
        bodyAfterToken,
        tone: "warn",
        spinner: false,
        dot: false,
        label: `⚠ ${labelName} read this as text, not a command`,
        popover: {
          title: `${labelName} ${token}`,
          description: `${labelName} sent this message to the model without recognizing ${token} as one of its slash commands.`,
          source: `Observed in ${labelName}'s session log${clockSuffix}`,
        },
      };
    }
    return {
      name,
      token,
      bodyAfterToken,
      tone: "ok",
      spinner: false,
      dot: false,
      label: `✓ ${labelName} ran ${token}`,
      popover: {
        title: `${labelName} ${token}`,
        description: itemCommand.description ?? null,
        source: `Confirmed by ${labelName}'s session log${clockSuffix}`,
      },
    };
  }

  // 3. Transcript row echoed after this browser got a provider reply confirming it ran.
  if (sendCommandReply?.ran) {
    return {
      name,
      token,
      bodyAfterToken,
      tone: "ok",
      spinner: false,
      dot: false,
      label: `✓ ${labelName} ran ${token}`,
      popover: {
        title: `${labelName} ${token}`,
        description:
          sendCommandReply.turn_started === false
            ? "Ran without starting a new model turn."
            : sendCommandReply.turn_started === true
              ? "Ran and started a model turn."
              : null,
        source: `Confirmed by ${labelName}'s reply${clockSuffix}`,
      },
    };
  }

  // 4. Transcript row from a provider that never confirms commands (Cursor), when sent via Longhouse.
  if (isLonghouseAuthored && confirmation === "none") {
    return {
      name,
      token,
      bodyAfterToken,
      tone: "wait",
      spinner: false,
      dot: false,
      label: `Typed into ${labelName} · ${labelName} doesn't confirm commands`,
      popover: {
        title: `${labelName} ${token}`,
        description: null,
        source: `Typed into ${labelName}; ${labelName} does not report whether a command ran${clockSuffix}`,
      },
    };
  }

  // 5. Historical or unconfirmed transcript row with a leading `/command`: show the chip
  //    without fabricating confirmation we don't have.
  return {
    name,
    token,
    bodyAfterToken,
    tone: "wait",
    spinner: false,
    dot: false,
    label: isLonghouseAuthored ? `Sent ${token} via Longhouse` : null,
    popover: null,
  };
}

const GOAL_END_MARKER_LINE_RE = /^[ \t]*<!--\s*GOAL_(?:COMPLETE|CANCELLED)\s*-->[ \t]*$/;

/**
 * Strip standalone Antigravity goal-end HTML comment lines from assistant prose
 * so neither ReactMarkdown nor the iOS hand-rolled markdown renderer leaks them.
 * Quoted markers inside code fences or inline prose stay intact.
 */
export function stripGoalEndMarkers(text: string): string {
  if (!text.includes("GOAL_COMPLETE") && !text.includes("GOAL_CANCELLED")) {
    return text;
  }
  const lines = text.split("\n");
  const out: string[] = [];
  let inFence = false;
  for (const line of lines) {
    if (/^\s*(`{3,}|~{3,})/.test(line)) {
      inFence = !inFence;
      out.push(line);
      continue;
    }
    if (!inFence && GOAL_END_MARKER_LINE_RE.test(line)) {
      continue;
    }
    out.push(line);
  }
  return out.join("\n").replace(/\n{3,}/g, "\n\n").trimEnd();
}

/** Compact duration for goal bars, chips and end dividers (`3h 41m`, `22m`, `45s`). */
export function formatGoalDuration(seconds: number): string {
  const whole = Math.max(0, Math.floor(seconds));
  if (whole < 60) return `${whole}s`;
  const minutes = Math.floor(whole / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  const rem = minutes % 60;
  return rem > 0 ? `${hours}h ${rem}m` : `${hours}h`;
}

export interface GoalEndAction {
  kind: "command" | "message";
  text: string;
  buttonLabel: string;
  pendingLabel: string;
  title: string;
}

/**
 * How the "End goal" button works per provider (honest about what it sends).
 * Codex and OMP Console run `/goal clear`; Antigravity has no RPC and must ask
 * the model to emit `GOAL_CANCELLED`.
 */
export function goalEndActionForProvider(
  provider: string | null | undefined,
): GoalEndAction {
  const key = (provider ?? "").trim().toLowerCase();
  if (key === "codex" || key === "omp") {
    return {
      kind: "command",
      text: "/goal clear",
      buttonLabel: "End goal",
      pendingLabel: `Ending ${slashProviderLabel(provider)} goal…`,
      title: `Send /goal clear to ${slashProviderLabel(provider)}`,
    };
  }
  const label = slashProviderLabel(provider);
  return {
    kind: "message",
    text: "Cancel the goal.",
    buttonLabel: "End goal",
    pendingLabel: `Asked ${label} to end the goal · waiting for it to confirm`,
    title: `Send "Cancel the goal." so ${label} stops the goal loop`,
  };
}
