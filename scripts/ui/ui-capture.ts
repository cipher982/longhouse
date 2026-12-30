#!/usr/bin/env bun
/**
 * UI Capture Script - Debug bundle generator for agent workflows
 *
 * Produces a debug bundle, not just a screenshot:
 * - Screenshots (page + key components)
 * - Playwright trace (time-travel debugging)
 * - Console logs + network failures
 * - Accessibility snapshot (JSON)
 * - Manifest.json with metadata
 *
 * Nothing needs to be running first: fixture scenes answer every API call from
 * Playwright routes, and the script starts Vite itself (and stops it) when
 * nothing is listening on FRONTEND_URL. Demo-data scenes still need the backend.
 *
 * Usage:
 *   bunx tsx scripts/ui/ui-capture.ts [page] [--scene=X] [--viewport=X] [--output=X] [--all] [--no-trace] [--probe=sel1,sel2] [--wheel-map] [--css-variant=X] [--action=step;step] [--sweep]
 *
 * --sweep opens every menu and disclosure on the page after the screenshot
 * and fails the capture if anything it opens as an overlay is off-screen,
 * covered or clipped (scripts/ui/popover-sweep.ts); <page>-popovers.json
 * lists what it opened and what failed. SWEEP_SHOTS=1 also saves a frame of
 * each opened overlay.
 *
 * --action runs steps after the page settles and before the screenshot, so a
 * frame can show an opened popover, dialog, or dragged split: `click:<selector>`,
 * `press:<key>` (Playwright key names, e.g. `press:Meta+k`), or
 * `drag:<selector>:<dx>[,<dy>]`, separated by ";".
 *
 * --css-variant injects scripts/ui/css-variants/<X>.css after the page loads:
 * a layout experiment to look at, never shipped CSS (e.g. terminal density).
 *
 * --wheel-map sends a real wheel event at every 40px cell and writes
 * <page>-wheelmap.txt/.json: which scroll container moved (or "." = nothing),
 * so gutters and rails that fail to scroll the transcript show up as dead cells.
 *
 * --probe writes <page>-probe.json with the bounding box and key computed
 * styles of each selector (first match), so a layout can be measured, not
 * just eyeballed.
 *
 * Examples:
 *   bunx tsx scripts/ui/ui-capture.ts timeline
 *   bunx tsx scripts/ui/ui-capture.ts --scene=empty
 *   bunx tsx scripts/ui/ui-capture.ts timeline --scene=timeline-card-stress --viewport=mobile
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-detail-stress
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-prose-idle --viewport=2000x1200 --css-variant=terminal
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-research-turn --viewport=2000x1200   # thoughts leading their tool calls
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-claude-narration --viewport=2000x1200   # Claude commentary leading its tool calls
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-agy-image-result   # Antigravity tool-result screenshots, one present and one unavailable
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-waiting-on-work   # a Console turn waiting on its own background work
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-subagents   # two subagents running, one back
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-subagents-crowd   # twelve: one line each, three back
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-running-call   # a long Bash call on a fresh work claim (…-uncertain: expired)
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-call-burst   # seven calls at once, no thoughts, live output
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-compacting   # Claude compacting its context mid-turn
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-omp-goal   # OMP goal mode mid-turn: header goal chip with plan pips, announced tool starts
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-input-outbox --viewport=mobile
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-remote-image-outbox --viewport=mobile
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-wake-origin
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-unrecorded-inputs
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-resume
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-ended   # the ended-run notice, resume and branch, no modal
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-tones   # one PNG per composer tone (--tone=idle: only that one)
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-background-notices   # collapsed and expanded PNGs
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-parked-close
 *   bunx tsx scripts/ui/ui-capture.ts session-detail --scene=session-demo-shell   # the read-only demo's banner under the app bar
 *   bunx tsx scripts/ui/ui-capture.ts devices --scene=devices-revoke
 *   bunx tsx scripts/ui/ui-capture.ts landing --scene=provider-support --viewport=desktop-tall
 *   bunx tsx scripts/ui/ui-capture.ts machines
 *   bunx tsx scripts/ui/ui-capture.ts --all
 */

import { chromium } from "../playwright-store-auto.mjs";
import type { BrowserContext, Page, Route } from "playwright";
import { execSync } from "child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "fs";
import path from "path";
import { pathToFileURL } from "url";
import { sweepPopovers, type PopoverFailure } from "./popover-sweep";
import { ensureFrontend, REPO_ROOT } from "./frontend";
import {
  buildSessionDetailsRawFixture,
  buildSessionBackgroundNoticesFixture,
  buildSessionTaskStreamsFixture,
  buildSessionClaudeFidelityFixture,
  buildSessionDetailStressFixture,
  buildSessionParkedCloseFixture,
  buildSessionAntigravityBackgroundFixture,
  buildSessionProseIdleFixture,
  buildSessionConsoleFixture,
  buildSessionConsoleModelFailedFixture,
  buildSessionConsoleRunningFixture,
  buildSessionWaitingOnWorkFixture,
  buildSessionSubagentsFixture,
  buildSessionHelmConsoleContinueFixture,
  buildSessionShadowConsoleContinueFixture,
  buildSessionResearchTurnFixture,
  buildSessionMathFixture,
  buildSessionClaudeNarrationFixture,
  buildSessionAgyImageResultFixture,
  buildSessionCallBurstFixture,
  buildSessionRunningCallFixture,
  buildSessionCompactingFixture,
  buildSessionOmpGoalFixture,
  buildSessionUnrecordedInputsFixture,
  buildSessionSendReceiptsFixture,
  buildSessionHeldSteerFixture,
  buildSessionSendGoalReplyFixture,
  SESSION_HELD_STEER_RECEIPTS,
  buildRailSessionsFixture,
  buildSessionQuestionFixture,
  buildSessionAttentionFixture,
  buildSessionResumeFixture,
  buildSessionStaleObservationFixture,
  buildSessionToneFixture,
  SESSION_DETAIL_STRESS_NOW,
  SESSION_DETAIL_STRESS_SESSION_ID,
  SESSION_WAKE_ORIGIN_INPUT_RECEIPTS,
  SESSION_UNRECORDED_INPUT_RECEIPTS,
  SESSION_SEND_STARTING_RECEIPTS,
  SESSION_SEND_OFFLINE_RECEIPTS,
  SESSION_SEND_GOAL_REPLY_RECEIPTS,
  SESSION_TONES,
  type SessionTone,
} from "../ui-fixtures/sessionDetailStress";
import { answerTranscript } from "../ui-fixtures/transcriptServer";
import { captureWheelMap } from "./wheel-map";
import { SPEED_FIXTURE } from "../../web/src/features/speed/__tests__/speedFixture";
import { buildFirstRunMachineFixture, FIRST_RUN_NOW } from "../ui-fixtures/firstRun";
import { buildFirstRunMachinesSummary, buildMachinesFleetFixture, buildSyncStoppedMachinesFixture } from "../ui-fixtures/machinesFleet";
import { buildImportStatusFixture, type ImportScene } from "../ui-fixtures/importStatus";
import { buildTimelineCardStressFixture } from "../ui-fixtures/timelineCardStress";
import { buildTimelineHearthFixture, buildTimelineHearthStreamBatch } from "../ui-fixtures/timelineHearth";
import {
  buildHostLinkFixture,
  type HostLinkFixtureState,
} from "../ui-fixtures/hostLink";
import {
  LANDING_SEARCH_QUERY,
  buildLandingSessionFixture,
  buildLandingTimelineFixture,
} from "../ui-fixtures/landingShowcase";

export const PAGE_DEFINITIONS = {
  timeline: { path: "/timeline" },
  "session-detail": { path: `/timeline/${SESSION_DETAIL_STRESS_SESSION_ID}` },
  // The new-session composer beside the rail (SCENE=new-session).
  "new-session": { path: "/timeline/new" },
  // The empty pane beside the rail that Done leaves (SCENE=new-session).
  "session-rail-empty": { path: "/timeline/done" },
  machines: { path: "/machines" },
  "machine-detail": { path: "/machines/cinder" },
  speed: { path: "/speed" },
  settings: { path: "/settings" },
  profile: { path: "/profile" },
  integrations: { path: "/settings/integrations" },
  devices: { path: "/settings/devices" },
  // The public marketing page (always reachable, even when authenticated).
  landing: { path: "/landing" },
  // A public info page: static copy. Capture it with SCENE=first-run so the
  // app shell's API calls are answered by fixtures, not proxied to a real host.
  security: { path: "/security" },
  // A public docs page: the docs are their own lazy chunk (app/routeChunks.ts).
  docs: { path: "/docs/cli" },
  // The self-host password sign-in. Only the `login` scene can render it.
  login: { path: "/login" },
} as const;
type PageName = keyof typeof PAGE_DEFINITIONS;
const PAGES = Object.keys(PAGE_DEFINITIONS) as PageName[];
const PUBLIC_PAGES: readonly PageName[] = ["landing", "security", "docs"];
const ALL_CAPTURE_PAGES = PAGES.filter(
  (pageName) =>
    pageName !== "session-detail" &&
    pageName !== "new-session" &&
    pageName !== "session-rail-empty" &&
    pageName !== "login" &&
    !PUBLIC_PAGES.includes(pageName),
);

const SCENES = [
  "empty",
  // The /speed dashboard on a fixture ledger (PAGE=speed).
  "speed",
  "demo",
  "onboarding-modal",
  "missing-api-key",
  "timeline-card-stress",
  "timeline-error",
  "timeline-catching-up",
  "timeline-hearth",
  "host-link-updating",
  "host-link-slow-update",
  "host-link-reload",
  "launch-unavailable",
  "launch-no-machines",
  "launch-model-picker",
  "launch-model-picked",
  "launch-model-search",
  "launch-workspace-picker",
  "launch-agent-picker",
  "launch-agent-signin",
  "new-session",
  "new-session-input-error",
  "session-detail-stress",
  "session-prose-idle",
  "session-math",
  "session-research-turn",
  "session-claude-narration",
  "session-agy-image-result",
  "session-running-call",
  "session-running-call-uncertain",
  "session-call-burst",
  "session-compacting",
  "session-omp-goal",
  "session-console",
  "session-console-running",
  "session-waiting-on-work",
  "session-subagents",
  "session-subagents-crowd",
  "session-console-model-failed",
  "session-helm-console-continue",
  "session-shadow-console-continue",
  "session-input-outbox",
  "session-remote-image-outbox",
  "session-wake-origin",
  "session-unrecorded-inputs",
  "session-send-starting",
  "session-send-offline",
  "session-send-goal-reply",
  "session-held-steer",
  "session-question",
  "session-attention",
  "session-resume",
  "session-ended",
  "session-stale-observation",
  "session-tones",
  "session-details-raw",
  "session-background-notices",
  "session-task-streams",
  "session-claude-fidelity",
  "session-parked-close",
  "session-antigravity-background",
  "session-demo-shell",
  "landing",
  "landing-search",
  "landing-session",
  "provider-support",
  "first-run",
  "first-run-machine",
  "first-import",
  "first-ready",
  "device-approved",
  "first-run-sync-stopped",
  "login",
  "devices-revoke",
  "devices-list",
  "machines-fleet",
  "machines-unavailable",
  "import-mid",
  "import-asleep",
  "import-limit",
] as const;
type SceneName = (typeof SCENES)[number];

/** Curated landing-page showcase data (scripts/ui-fixtures/landingShowcase.ts). */
const LANDING_TIMELINE_SCENES: readonly SceneName[] = ["landing", "landing-search"];
// Scenes that render the launch sheet with a machine that has run models.
const LAUNCH_MODEL_SCENES: readonly SceneName[] = [
  "launch-model-picker",
  "launch-model-picked",
  "launch-model-search",
  "launch-workspace-picker",
  "launch-agent-picker",
  "launch-agent-signin",
  "new-session",
  "new-session-input-error",
];
// Scenes whose frames show the WebGL Hearth fires moving (the Timeline inbox;
// the compact 16x22 session rail intentionally renders static SVG glyphs).
const HEARTH_MOTION_SCENES: readonly SceneName[] = ["timeline-hearth"];
// The marketing page's provider chart reads the generated contract, no fixture.
const PROVIDER_SUPPORT_SCENE: SceneName = "provider-support";
const LANDING_SCENES: readonly SceneName[] = [...LANDING_TIMELINE_SCENES, "landing-session", PROVIDER_SUPPORT_SCENE];
// A brand-new Runtime Host: no sessions, no machines. The timeline shows its
// connect command; the machines page opens its Connect a machine sheet.
const FIRST_RUN_SCENE: SceneName = "first-run";
// The same host a moment later: one Machine Agent online and five imported
// sessions with no live evidence. Timeline and Machines show it.
const FIRST_RUN_MACHINE_SCENE: SceneName = "first-run-machine";
// The same sessions on a box with no systemd (WSL, a container): onboard
// imported them once and nothing keeps the Machine Agent running, so Timeline
// and Machines say sync is not running there and how to start it.
const SYNC_STOPPED_SCENE: SceneName = "first-run-sync-stopped";
const SYNC_STOPPED_MACHINE = "alex-wsl";
// The self-host password sign-in, signed out, with password auth configured.
const LOGIN_SCENE: SceneName = "login";
// The public read-only demo's shell around the prose-idle session: its banner
// sits under the app bar, where the bar's menus open.
const DEMO_SHELL_SCENE: SceneName = "session-demo-shell";
// The Devices page with a machine holding two valid tokens (each `longhouse
// auth` mints one) and a revoked one, framed on the revoke-machine confirmation.
// The workbench has an agent that is signed out there.
const LAUNCH_SIGNED_OUT_SCENES: readonly SceneName[] = ["launch-workspace-picker", "launch-agent-picker", "launch-agent-signin"];
const DEVICES_REVOKE_SCENE: SceneName = "devices-revoke";
// The same Devices page at rest, nothing opened, so the sweep reaches its
// Create Token dialog.
const DEVICES_LIST_SCENE: SceneName = "devices-list";
const DEVICES_SCENES: readonly SceneName[] = [DEVICES_REVOKE_SCENE, DEVICES_LIST_SCENE, "device-approved"];
// A personal fleet (live Mac, signed-out bench box, idle box, a server with no
// live connection, quiet machines) for PAGE=machines and PAGE=machine-detail;
// machines-unavailable serves the same directory but fails the summary read.
const MACHINES_SCENES: readonly SceneName[] = ["machines-fleet", "machines-unavailable"];
// A first import of a large history, mid-flight (shipping) or with the laptop
// asleep: PAGE=timeline shows the inline panel above the newest sessions,
// PAGE=machines the full one above the fleet.
const IMPORT_SCENES: readonly SceneName[] = ["import-mid", "import-asleep", "import-limit"];
const HOST_LINK_SCENES: readonly SceneName[] = [
  "host-link-updating",
  "host-link-slow-update",
  "host-link-reload",
];

// A stand-in for the screenshot an Antigravity tool result carries: served for
// every /api/media/* request in the session-agy-image-result scene.
const AGY_STATUS_SCREENSHOT_SVG = `<svg xmlns="http://www.w3.org/2000/svg" width="960" height="540" viewBox="0 0 960 540"><rect width="960" height="540" fill="#101418"/><text x="32" y="56" font-family="Helvetica, Arial, sans-serif" font-size="28" fill="#e6edf3">Service status</text>${[
  ["api", "#2ea043"],
  ["web", "#2ea043"],
  ["queue-worker", "#da3633"],
  ["sync-job", "#da3633"],
  ["search", "#2ea043"],
  ["billing", "#d29922"],
]
  .map(([name, color], index) => `<rect x="${32 + (index % 3) * 304}" y="${100 + Math.floor(index / 3) * 200}" width="280" height="168" rx="12" fill="#161b22" stroke="${color}" stroke-width="4"/><text x="${52 + (index % 3) * 304}" y="${160 + Math.floor(index / 3) * 200}" font-family="Helvetica, Arial, sans-serif" font-size="24" fill="#e6edf3">${name}</text>`)
  .join("")}</svg>`;

const SESSION_DETAIL_SCENES: readonly SceneName[] = [
  "landing-session",
  "session-detail-stress",
  "session-prose-idle",
  "session-math",
  "session-research-turn",
  "session-claude-narration",
  "session-agy-image-result",
  "session-running-call",
  "session-running-call-uncertain",
  "session-call-burst",
  "session-compacting",
  "session-omp-goal",
  "session-console",
  "session-console-running",
  "session-waiting-on-work",
  "session-subagents",
  "session-subagents-crowd",
  "session-console-model-failed",
  "session-helm-console-continue",
  "session-shadow-console-continue",
  "session-input-outbox",
  "session-remote-image-outbox",
  "session-wake-origin",
  "session-unrecorded-inputs",
  "session-send-starting",
  "session-send-offline",
  "session-send-goal-reply",
  "session-held-steer",
  "session-question",
  "session-attention",
  "session-resume",
  "session-ended",
  "session-stale-observation",
  "session-tones",
  "session-parked-close",
  "session-antigravity-background",
  "session-details-raw",
  "session-background-notices",
  "session-task-streams",
  "session-claude-fidelity",
  "session-demo-shell",
];

const VIEWPORT_PRESETS = {
  desktop: {
    width: 1280,
    height: 720,
    isMobile: false,
    hasTouch: false,
    deviceScaleFactor: 1,
  },
  mobile: {
    width: 390,
    height: 844,
    isMobile: true,
    hasTouch: true,
    deviceScaleFactor: 3,
  },
  // The whole timeline fixture in one frame, at 2x so small instruments
  // (status lamps, chips) can be inspected, not just located.
  "desktop-tall": {
    width: 1280,
    height: 1400,
    isMobile: false,
    hasTouch: false,
    deviceScaleFactor: 2,
  },
  "mobile-small": {
    width: 375,
    height: 667,
    isMobile: true,
    hasTouch: true,
    deviceScaleFactor: 2,
  },
} as const;
type ViewportPresetName = keyof typeof VIEWPORT_PRESETS;
type ViewportConfig = {
  width: number;
  height: number;
  isMobile: boolean;
  hasTouch: boolean;
  deviceScaleFactor: number;
};

interface Options {
  page: PageName;
  scene: SceneName;
  output: string;
  baseUrl: string;
  backendUrl: string;
  trace: boolean;
  all: boolean;
  viewportName: string;
  viewport: ViewportConfig;
  probe: string[];
  wheelMap: boolean;
  cssVariant: string | null;
  actions: string[];
  sweep: boolean;
  /** session-tones: only this tone. */
  tone: SessionTone | null;
}

type A11yFormat = "json" | "yaml" | "none";

interface CaptureResult {
  screenshotPath?: string;
  a11yPath?: string;
  a11yFormat: A11yFormat;
  error?: string;
  popoverFailures?: PopoverFailure[];
}

function formatError(error: unknown): { message: string; detail: string } {
  if (error instanceof Error) {
    return { message: error.message, detail: error.stack ?? error.message };
  }
  const message = String(error);
  return { message, detail: message };
}

function parseArgs(): Options {
  const args = process.argv.slice(2);

  // Find page argument (positional, not prefixed with --)
  const pageArg = args.find((a): a is PageName => {
    return !a.startsWith("--") && a in PAGE_DEFINITIONS;
  });

  // Parse named arguments
  const sceneArg = args
    .find((a) => a.startsWith("--scene="))
    ?.split("=")[1] as SceneName | undefined;
  const viewportArg = args.find((a) => a.startsWith("--viewport="))?.split("=")[1];
  const outputArg = args.find((a) => a.startsWith("--output="))?.split("=")[1];
  const noTrace = args.includes("--no-trace");
  const probeArg = args.find((a) => a.startsWith("--probe="))?.slice("--probe=".length);
  const all = args.includes("--all");
  const wheelMap = args.includes("--wheel-map");
  const cssVariant = args.find((a) => a.startsWith("--css-variant="))?.slice("--css-variant=".length) || null;
  const actionArg = args.find((a) => a.startsWith("--action="))?.slice("--action=".length) ?? "";
  const sweep = args.includes("--sweep");
  const toneArg = args.find((a) => a.startsWith("--tone="))?.slice("--tone=".length);
  const tone = SESSION_TONES.find((known) => known === toneArg) ?? null;
  if (toneArg && !tone) throw new Error(`--tone takes ${SESSION_TONES.join(", ")}; got ${toneArg}`);

  const timestamp = new Date().toISOString().replace(/[:.]/g, "-").slice(0, 19);
  const parsedViewport = parseViewport(viewportArg);

  return {
    page: (pageArg as PageName) || "timeline",
    scene: sceneArg || "demo",
    output: outputArg || `artifacts/ui-capture/${timestamp}`,
    baseUrl: process.env.FRONTEND_URL || "http://localhost:47200",
    backendUrl: process.env.BACKEND_URL || "http://localhost:47300",
    trace: !noTrace,
    all,
    viewportName: viewportArg || "desktop",
    viewport: parsedViewport,
    probe: probeArg ? probeArg.split(",").map((s) => s.trim()).filter(Boolean) : [],
    wheelMap,
    cssVariant,
    actions: actionArg.split(";").map((step) => step.trim()).filter(Boolean),
    sweep,
    tone,
  };
}

function parseViewport(value: string | undefined): ViewportConfig {
  if (!value || value === "desktop") {
    return { ...VIEWPORT_PRESETS.desktop };
  }

  if (value in VIEWPORT_PRESETS) {
    return { ...VIEWPORT_PRESETS[value as ViewportPresetName] };
  }

  const match = /^(\d+)x(\d+)(?:@(\d+))?$/.exec(value);
  if (!match) {
    throw new Error(
      `Unsupported viewport "${value}". Use one of ${Object.keys(VIEWPORT_PRESETS).join(", ")}, WIDTHxHEIGHT, or WIDTHxHEIGHT@SCALE.`,
    );
  }

  const width = Number.parseInt(match[1], 10);
  const height = Number.parseInt(match[2], 10);
  if (match[3]) {
    return { width, height, isMobile: false, hasTouch: false, deviceScaleFactor: Number.parseInt(match[3], 10) };
  }

  return {
    width,
    height,
    isMobile: width <= 768,
    hasTouch: width <= 768,
    deviceScaleFactor: width <= 768 ? 3 : 1,
  };
}

/** The catalog state the timeline-catching-up scene flips while it runs. */
const catchingUpScene = { down: false };

function sceneUsesMockApi(scene: SceneName): boolean {
  return (
    scene === "speed" ||
    scene === "timeline-card-stress" ||
    scene === "timeline-error" ||
    scene === "timeline-catching-up" ||
    scene === "timeline-hearth" ||
    HOST_LINK_SCENES.includes(scene) ||
    scene === "launch-unavailable" ||
    scene === "launch-no-machines" ||
    scene === "launch-model-picker" ||
    scene === "launch-model-picked" ||
    scene === "launch-model-search" ||
    scene === "launch-workspace-picker" ||
    scene === "launch-agent-picker" ||
    scene === "launch-agent-signin" ||
    scene === "new-session" ||
    scene === "new-session-input-error" ||
    LANDING_TIMELINE_SCENES.includes(scene) ||
    scene === "landing-session" ||
    scene === PROVIDER_SUPPORT_SCENE ||
    scene === "session-detail-stress" ||
    scene === "session-prose-idle" ||
    scene === "session-math" ||
    scene === "session-research-turn" ||
    scene === "session-claude-narration" ||
    scene === "session-agy-image-result" ||
    scene === "session-running-call" ||
    scene === "session-running-call-uncertain" ||
    scene === "session-call-burst" ||
    scene === "session-compacting" ||
    scene === "session-omp-goal" ||
    scene === "session-console" ||
    scene === "session-console-running" ||
    scene === "session-waiting-on-work" ||
    scene === "session-subagents" ||
    scene === "session-subagents-crowd" ||
    scene === "session-console-model-failed" ||
    scene === "session-helm-console-continue" ||
    scene === "session-shadow-console-continue" ||
    scene === "session-input-outbox" ||
    scene === "session-remote-image-outbox" ||
    scene === "session-wake-origin" ||
    scene === "session-unrecorded-inputs" ||
    scene === "session-send-starting" ||
    scene === "session-send-offline" ||
    scene === "session-send-goal-reply" ||
    scene === "session-held-steer" ||
    scene === "session-question" ||
    scene === "session-attention" ||
    scene === "session-resume" ||
    scene === "session-ended" ||
    scene === "session-stale-observation" ||
    scene === "session-tones" ||
    scene === "session-parked-close" ||
    scene === "session-antigravity-background" ||
    scene === "session-details-raw" ||
    scene === "session-background-notices" ||
    scene === "session-task-streams" ||
    scene === "session-claude-fidelity" ||
    scene === DEMO_SHELL_SCENE ||
    scene === FIRST_RUN_SCENE ||
    scene === FIRST_RUN_MACHINE_SCENE ||
    scene === "first-import" || scene === "first-ready" ||
    scene === SYNC_STOPPED_SCENE ||
    scene === LOGIN_SCENE ||
    DEVICES_SCENES.includes(scene) ||
    MACHINES_SCENES.includes(scene) ||
    IMPORT_SCENES.includes(scene)
  );
}

// Click to launch sheet on crunch (4 vCPUs, 2 captures at a time, Vite dev server),
// measured 2026-11-12 over 24 captures: 1.0 to 6.9 s, past the 5 s limit that
// failed about half the launch frames. 20 s is 2.9x the slowest measurement.
const LAUNCH_SHEET_TIMEOUT_MS = 20_000;

const CSS_VARIANTS_DIR = path.join(REPO_ROOT, "scripts/ui/css-variants");

function cssVariantPath(name: string): string {
  return path.join(CSS_VARIANTS_DIR, `${name}.css`);
}

function validateOptions(opts: Options): void {
  if (opts.cssVariant && !existsSync(cssVariantPath(opts.cssVariant))) {
    throw new Error(`--css-variant=${opts.cssVariant}: no ${path.relative(REPO_ROOT, cssVariantPath(opts.cssVariant))}`);
  }
  if ((opts.scene === PROVIDER_SUPPORT_SCENE) !== (opts.page === "landing")) {
    throw new Error(`PAGE=landing and --scene=${PROVIDER_SUPPORT_SCENE} capture only each other.`);
  }
  if (DEVICES_SCENES.includes(opts.scene) && opts.page !== "devices") {
    throw new Error(`--scene=${opts.scene} captures PAGE=devices only.`);
  }
  if ((opts.scene === LOGIN_SCENE) !== (opts.page === "login")) {
    throw new Error(`PAGE=login and --scene=${LOGIN_SCENE} capture only each other.`);
  }
  if ((opts.scene === FIRST_RUN_MACHINE_SCENE || opts.scene === SYNC_STOPPED_SCENE) && !["timeline", "machines", "machine-detail"].includes(opts.page)) {
    throw new Error(`--scene=${opts.scene} captures PAGE=timeline, PAGE=machines or PAGE=machine-detail.`);
  }
  if (MACHINES_SCENES.includes(opts.scene) && opts.page !== "machines" && opts.page !== "machine-detail") {
    throw new Error(`--scene=${opts.scene} captures PAGE=machines or PAGE=machine-detail.`);
  }
  if (IMPORT_SCENES.includes(opts.scene) && opts.page !== "timeline" && opts.page !== "machines") {
    throw new Error(`--scene=${opts.scene} captures PAGE=timeline or PAGE=machines.`);
  }
  if (HOST_LINK_SCENES.includes(opts.scene) && opts.page !== "timeline") {
    throw new Error(`--scene=${opts.scene} captures PAGE=timeline only.`);
  }
  if (opts.page === "session-detail" && !SESSION_DETAIL_SCENES.includes(opts.scene)) {
    throw new Error(`session-detail requires one of: ${SESSION_DETAIL_SCENES.map((s) => `--scene=${s}`).join(", ")}.`);
  }
  if (SESSION_DETAIL_SCENES.includes(opts.scene) && opts.page !== "session-detail") {
    throw new Error(`--scene=${opts.scene} captures PAGE=session-detail only.`);
  }
  if (opts.all && SESSION_DETAIL_SCENES.includes(opts.scene)) {
    throw new Error("Session-detail scenes capture PAGE=session-detail only; omit ALL=1.");
  }
}

function getPagesToCapture(opts: Options): PageName[] {
  if (!opts.all) {
    return [opts.page];
  }
  // Session detail needs a concrete session ID and fixture; keep it explicit
  // instead of smuggling a synthetic route into the generic app sweep.
  return [...ALL_CAPTURE_PAGES];
}

async function checkDevRunning(backendUrl: string): Promise<boolean> {
  try {
    const response = await fetch(`${backendUrl}/api/health`);
    return response.ok;
  } catch {
    return false;
  }
}

async function seedScene(
  scene: SceneName,
  backendUrl: string,
  pagesToCapture: PageName[],
): Promise<void> {
  if (sceneUsesMockApi(scene)) {
    return;
  }

  const capturesTimeline = pagesToCapture.includes("timeline");

  switch (scene) {
    case "empty":
      // Session seeding/resetting only applies to captures that include timeline.
      if (!capturesTimeline) return;
      // Clear all sessions for true empty state
      try {
        const response = await fetch(`${backendUrl}/api/system/reset-sessions`, {
          method: "POST",
        });
        if (!response.ok) {
          console.warn(
            `  Warning: reset-sessions failed (${response.status} ${response.statusText})`
          );
        }
      } catch (error) {
        const { message } = formatError(error);
        console.warn(`  Warning: reset-sessions failed (${message})`);
      }
      break;
    case "demo":
      if (!capturesTimeline) return;
      try {
        const response = await fetch(`${backendUrl}/api/system/seed-demo-sessions`, {
          method: "POST",
        });
        if (!response.ok) {
          console.warn(
            `  Warning: seed-demo-sessions failed (${response.status} ${response.statusText})`
          );
        }
      } catch (error) {
        const { message } = formatError(error);
        console.warn(`  Warning: seed-demo-sessions failed (${message})`);
      }
      break;
    case "onboarding-modal":
      // Reset user state to trigger onboarding (if endpoint exists)
      try {
        const response = await fetch(`${backendUrl}/api/system/reset-onboarding`, {
          method: "POST",
        });
        if (!response.ok) {
          console.warn(
            `  Warning: reset-onboarding failed (${response.status} ${response.statusText})`
          );
        }
      } catch {
        console.warn("  Warning: reset-onboarding endpoint not available");
      }
      break;
    case "missing-api-key":
      // This scene relies on no API key being configured
      // In dev mode, we can't easily remove keys, so this is best-effort
      break;
  }
}

export async function installSceneMocks(
  context: BrowserContext,
  scene: SceneName,
  baseUrl: string,
  tone: SessionTone = "running",
  showcase?: { session?: ReturnType<typeof buildLandingSessionFixture>; beforeFollowUp?: boolean },
): Promise<void> {
  if (!sceneUsesMockApi(scene)) {
    return;
  }

  const appOrigin = new URL(baseUrl).origin;
  // Tone scenes re-install per frame; drop the previous handler first.
  await context.unroute(`${appOrigin}/api/**`);

  if (SESSION_DETAIL_SCENES.includes(scene)) {
    const fixture =
      scene === "landing-session"
        ? showcase?.session ?? buildLandingSessionFixture()
        : scene === "session-resume" || scene === "session-ended"
        ? buildSessionResumeFixture()
        : scene === "session-prose-idle" || scene === DEMO_SHELL_SCENE
          ? buildSessionProseIdleFixture()
        : scene === "session-math"
          ? buildSessionMathFixture()
        : scene === "session-research-turn"
          ? buildSessionResearchTurnFixture()
        : scene === "session-claude-narration"
          ? buildSessionClaudeNarrationFixture()
        : scene === "session-agy-image-result"
          ? buildSessionAgyImageResultFixture()
        : scene === "session-running-call" || scene === "session-running-call-uncertain"
          ? buildSessionRunningCallFixture(scene === "session-running-call-uncertain")
        : scene === "session-call-burst"
          ? buildSessionCallBurstFixture()
        : scene === "session-compacting"
          ? buildSessionCompactingFixture()
        : scene === "session-omp-goal"
          ? buildSessionOmpGoalFixture()
        : scene === "session-console"
          ? buildSessionConsoleFixture()
        : scene === "session-console-running"
          ? buildSessionConsoleRunningFixture()
        : scene === "session-waiting-on-work"
          ? buildSessionWaitingOnWorkFixture()
        : scene.startsWith("session-subagents")
          ? buildSessionSubagentsFixture(scene === "session-subagents-crowd" ? "crowd" : "three")
        : scene === "session-console-model-failed"
          ? buildSessionConsoleModelFailedFixture()
        : scene === "session-helm-console-continue"
          ? buildSessionHelmConsoleContinueFixture()
        : scene === "session-shadow-console-continue"
          ? buildSessionShadowConsoleContinueFixture()
        : scene === "session-unrecorded-inputs"
          ? buildSessionUnrecordedInputsFixture()
        : scene === "session-send-starting" || scene === "session-send-offline"
          ? buildSessionSendReceiptsFixture()
        : scene === "session-held-steer"
          ? buildSessionHeldSteerFixture()
        : scene === "session-send-goal-reply"
          ? buildSessionSendGoalReplyFixture()
        : scene === "session-question"
          ? buildSessionQuestionFixture()
          : scene === "session-attention"
          ? buildSessionAttentionFixture()
          : scene === "session-stale-observation"
          ? buildSessionStaleObservationFixture()
          : scene === "session-tones"
            ? buildSessionToneFixture(tone)
            : scene === "session-details-raw"
              ? buildSessionDetailsRawFixture()
            : scene === "session-background-notices"
              ? buildSessionBackgroundNoticesFixture()
              : scene === "session-task-streams"
              ? buildSessionTaskStreamsFixture()
              : scene === "session-claude-fidelity"
                ? buildSessionClaudeFidelityFixture()
              : scene === "session-parked-close"
                ? buildSessionParkedCloseFixture()
              : scene === "session-antigravity-background"
                ? buildSessionAntigravityBackgroundFixture()
              : buildSessionDetailStressFixture();
    const sessionBasePath = `/api/timeline/sessions/${fixture.session.id}`;

    // The scene's last reply embeds a web image in its markdown.
    if (scene === "session-agy-image-result") {
      await context.route("https://media.example.com/**", (route) =>
        route.fulfill({ status: 200, contentType: "image/svg+xml", body: AGY_STATUS_SCREENSHOT_SVG }),
      );
    }

    await context.route(`${appOrigin}/api/**`, async (route) => {
      const pathname = new URL(route.request().url()).pathname;

      if (pathname === sessionBasePath) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify(fixture.session),
        });
        return;
      }

      if (pathname === `${sessionBasePath}/thread`) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify(fixture.thread),
        });
        return;
      }

      if (pathname === `${sessionBasePath}/subagents`) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({ session_id: fixture.session.id, children: fixture.subagents ?? [] }),
        });
        return;
      }
      const worker = /^\/api\/timeline\/sessions\/([^/]+)\/transcript$/.exec(pathname)?.[1];
      if (worker && fixture.workerTranscripts?.[worker]) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify(answerTranscript({ session_id: worker, items: fixture.workerTranscripts[worker] }, route.request().postDataJSON())),
        });
        return;
      }
      if (pathname === `${sessionBasePath}/workspace`) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify(fixture.workspace),
        });
        return;
      }

      if (pathname === `${sessionBasePath}/transcript`) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify(
            answerTranscript({ session_id: fixture.session.id, items: fixture.projection.items }, route.request().postDataJSON()),
          ),
        });
        return;
      }

      if (pathname === `${sessionBasePath}/turns`) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify(fixture.turns),
        });
        return;
      }

      if (pathname === `${sessionBasePath}/turn-index`) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({ items: [] }),
        });
        return;
      }

      if (pathname === `${sessionBasePath}/resume-intent`) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({
            session_id: fixture.session.id,
            provider: "codex",
            machine_id: "device-cinder",
            machine_label: "cinder",
            cwd: "/Users/example/git/zerg",
            available: true,
            reason: null,
            argv: ["longhouse", "codex", "--cwd", "/Users/example/git/zerg", "--resume-session", fixture.session.id],
            command: `longhouse codex --cwd /Users/example/git/zerg --resume-session ${fixture.session.id}`,
            handoff: "terminal_command",
          }),
        });
        return;
      }

      // The rail warms its neighbours' workspaces while idle; they have no
      // transcript in this scene.
      if (/^\/api\/timeline\/sessions\/rail-[^/]+\/(workspace|transcript)$/.test(pathname)) {
        await route.fulfill({ status: 404, contentType: "application/json", body: "{}" });
        return;
      }

      // The session rail's list: the timeline's first page.
      if (pathname === "/api/timeline/sessions") {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify(buildRailSessionsFixture(fixture.session)),
        });
        return;
      }

      if (pathname === `${sessionBasePath}/workspace/stream` ||
          (scene === "session-shadow-console-continue" && pathname === "/api/timeline/sessions/stream")) {
        await route.fulfill({
          status: 204,
          body: "",
        });
        return;
      }

      // The waiting scene's machine offers its own model, so the chip reads clean.
      if ((scene === "session-waiting-on-work" || scene.startsWith("session-subagents")) && pathname.startsWith("/api/timeline/machines/") && pathname.endsWith("/models")) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({
            device_id: "cube-ws",
            providers: [{
              provider: "antigravity",
              multi_provider: false,
              default: { model: "gemini-4-neon", label: "gemini-4-neon", effort: "xhigh" },
              default_efforts: ["low", "medium", "high", "xhigh"],
              default_effort: "xhigh",
              models: [
                { model: "gemini-4-neon", label: "gemini-4-neon", source: "machine", device_id: "cube-ws", last_used_at: null, efforts: ["low", "medium", "high", "xhigh"], default_effort: "xhigh" },
              ],
            }],
          }),
        });
        return;
      }
      if (pathname === "/api/timeline/model-preferences" && route.request().method() === "PUT") {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({ provider: "claude", pinned: [] }),
        });
        return;
      }
      if ((scene === "session-console" || scene === "session-console-running" || scene === "session-console-model-failed" || scene === "session-helm-console-continue" || scene === "session-shadow-console-continue") && pathname.startsWith("/api/timeline/machines/") && pathname.endsWith("/models")) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({
            device_id: "device-cinder",
            providers: [{
            provider: "claude",
            multi_provider: false,
            cli_version: "2.1.285",
            catalog_fetched_at: hoursBeforeFixtureNow(0.1),
            supports_refresh: true,
            supports_probe: true,
            default: { model: "claude-opus-5-5", label: "Opus 5.5", effort: "high" },
            default_efforts: ["low", "medium", "high", "xhigh", "max"],
            default_effort: "high",
            pinned_models: ["claude-opus-5-5"],
            models: [
              { model: "claude-opus-5-5", label: "Opus 5.5", source: "machine", device_id: "device-cinder", last_used_at: hoursBeforeFixtureNow(0.05), efforts: ["low", "medium", "high", "xhigh", "max"], default_effort: "high", tier: "primary", pinned: true, description: "For complex work and everyday tasks" },
              { model: "claude-fable-5-2", label: "Fable 5.2", source: "machine", device_id: "device-cinder", last_used_at: null, efforts: ["low", "medium", "high", "xhigh", "max"], default_effort: "medium", tier: "primary", is_new: true, min_cli_version: "2.1.290", update_required: true, description: "For your toughest challenges" },
              { model: "claude-sonnet-5-5", label: "Sonnet 5.5", source: "machine", device_id: "device-cinder", last_used_at: hoursBeforeFixtureNow(72), efforts: ["low", "medium", "high", "xhigh", "max"], default_effort: "high", tier: "primary" },
              { model: "claude-haiku-5-5", label: "Haiku 5.5", source: "machine", device_id: "device-cinder", last_used_at: null, efforts: ["low", "medium", "high"], default_effort: "medium", tier: "primary" },
              { model: "claude-fable-5-1", label: "Fable 5.1", source: "machine", device_id: "device-cinder", last_used_at: hoursBeforeFixtureNow(24 * 8), efforts: ["low", "medium", "high", "xhigh", "max"], default_effort: "high", tier: "legacy" },
            ],
            }],
          }),
        });
        return;
      }

      if (scene === "session-agy-image-result" && pathname.startsWith("/api/media/")) {
        await route.fulfill({ status: 200, contentType: "image/svg+xml", body: AGY_STATUS_SCREENSHOT_SVG });
        return;
      }

      if (pathname === `/api/sessions/${fixture.session.id}/lock`) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({ locked: false }),
        });
        return;
      }

      if (pathname === `/api/sessions/${fixture.session.id}/inputs` && (scene === "landing-session" || scene === "session-prose-idle" || scene === "session-math" || scene === DEMO_SHELL_SCENE || scene === "session-research-turn" || scene === "session-claude-narration" || scene === "session-console" || scene === "session-console-running" || scene === "session-helm-console-continue" || scene === "session-shadow-console-continue")) {
        await route.fulfill({ status: 200, contentType: "application/json", body: "[]" });
        return;
      }

      if (
        pathname === `/api/sessions/${fixture.session.id}/inputs` &&
        (scene === "session-running-call" || scene === "session-running-call-uncertain")
      ) {
        // A message queued behind a 40-minute Bash call. While the machine
        // still reports the run the server serves the turns fresh, so the row
        // reads queued; with no signal (the expired claim) it says so plainly.
        const fresh = scene === "session-running-call";
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify([
            {
              id: 9101,
              live_input_id: "running-call-active-input",
              client_request_id: "running-call-active-input",
              text: "Run the Stage A basis search on the NAND family, then record round 4 in the essence doc.",
              intent: "auto",
              status: "delivered",
              delivery_status: "delivered",
              durable_event_id: "running-call-user-event",
              attachments: [],
              turn: { turn_id: "running-call-turn", run_id: "running-call-run", state: "active", is_fresh: fresh },
              created_at: "2026-04-15T15:24:00Z",
            },
            {
              id: 9102,
              live_input_id: "running-call-queued-input",
              client_request_id: "running-call-queued-input",
              text: "When it finishes, also note the wall-clock time in the doc.",
              intent: "auto",
              status: "queued",
              delivery_status: "queued",
              attachments: [],
              turn: { turn_id: "running-call-queued-turn", run_id: null, state: "queued", is_fresh: fresh },
              created_at: "2026-04-15T15:40:00Z",
            },
          ]),
        });
        return;
      }

      if (
        pathname === `/api/sessions/${fixture.session.id}/inputs` &&
        (scene === "session-send-starting" || scene === "session-send-offline")
      ) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify(
            scene === "session-send-starting" ? SESSION_SEND_STARTING_RECEIPTS : SESSION_SEND_OFFLINE_RECEIPTS,
          ),
        });
        return;
      }
      if (pathname === `/api/sessions/${fixture.session.id}/inputs` && scene === "session-send-goal-reply") {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify(SESSION_SEND_GOAL_REPLY_RECEIPTS),
        });
        return;
      }
      if (pathname === `/api/sessions/${fixture.session.id}/inputs` && scene === "session-held-steer") {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify(SESSION_HELD_STEER_RECEIPTS),
        });
        return;
      }
      if (pathname === `/api/sessions/${fixture.session.id}/inputs` && scene === "session-unrecorded-inputs") {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify(SESSION_UNRECORDED_INPUT_RECEIPTS),
        });
        return;
      }

      if (pathname === `/api/sessions/${fixture.session.id}/inputs` && scene === "session-input-outbox") {
        // The image send's receipt write landed after its request gave up
        // (2026-11-29 on dogfood), so the server holds it in delivering and
        // nothing will deliver it. The text send left no receipt at all.
        const orphan = {
          id: null,
          live_input_id: "orphan-image-receipt",
          client_request_id: "web-ui-orphan-image",
          text: "something broke sending you a message?",
          intent: "auto",
          status: "delivering",
          disposition: "accepted",
          delivery_status: "delivering",
          last_error: null,
          attachments: [],
          created_at: "2026-04-15T16:10:30Z",
        };
        const requested = new URL(route.request().url()).searchParams.get("client_request_id");
        const rows = requested && requested !== orphan.client_request_id ? [] : [orphan];
        await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(rows) });
        return;
      }
      if (pathname.startsWith(`/api/sessions/${fixture.session.id}/input-attachments/`) && scene === "session-remote-image-outbox") {
        await route.fulfill({ status: 200, contentType: "image/svg+xml", body: AGY_STATUS_SCREENSHOT_SVG });
        return;
      }
      if (pathname === `/api/sessions/${fixture.session.id}/inputs` && scene === "session-remote-image-outbox") {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify([
            {
              id: 9002,
              live_input_id: "remote-image-input",
              client_request_id: "remote-image-input",
              text: "",
              intent: "auto",
              status: "delivered",
              delivery_status: "delivered",
              attachments: [
                {
                  filename: "reference.png",
                  mime_type: "image/png",
                  byte_size: 123,
                  // The receipt lists where each image is served (signed in production).
                  url: `/api/sessions/${fixture.session.id}/input-attachments/remote-image-input/0?mt=fixture`,
                },
              ],
              turn: {
                turn_id: "remote-image-turn",
                receipt_id: "remote-image-input",
                run_id: "remote-image-run",
                state: "active",
                is_fresh: true,
              },
              created_at: "2026-04-15T16:10:45Z",
            },
            {
              id: 9003,
              live_input_id: "stale-console-input",
              client_request_id: "stale-console-input",
              text: "An older Console turn",
              intent: "auto",
              status: "delivered",
              delivery_status: "delivered",
              attachments: [],
              turn: {
                turn_id: "stale-console-turn",
                receipt_id: "stale-console-input",
                run_id: "stale-console-run",
                state: "active",
                is_fresh: false,
              },
              created_at: "2026-04-15T14:00:00Z",
            },
          ]),
        });
        return;
      }
      if (
        pathname === `/api/sessions/${fixture.session.id}/inputs` &&
        scene === "session-parked-close"
      ) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify([
            {
              id: 9002,
              live_input_id: "close-invocation-fixture",
              client_request_id: "close:invocation-fixture",
              origin: "longhouse",
              text: "Stopped 2 background tasks: watch the branch; run the integration tests",
              intent: "auto",
              status: "delivered",
              delivery_status: "delivered",
              turn: null,
              created_at: "2026-04-15T16:10:50Z",
            },
            {
              // A close whose processes were not all confirmed gone: the
              // server appends the cleanup line to the same notice text.
              id: 9003,
              live_input_id: "close-invocation-cleanup-fixture",
              client_request_id: "close:invocation-cleanup-fixture",
              origin: "longhouse",
              text:
                "Stopped 1 background task: tail the dev server log. Longhouse couldn't confirm all its " +
                "processes exited, and left any that remain alone.",
              intent: "auto",
              status: "delivered",
              delivery_status: "delivered",
              turn: null,
              created_at: "2026-04-15T16:11:20Z",
            },
          ]),
        });
        return;
      }
      if (
        pathname === `/api/sessions/${fixture.session.id}/inputs` &&
        scene === "session-wake-origin"
      ) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify(SESSION_WAKE_ORIGIN_INPUT_RECEIPTS),
        });
        return;
      }
      if (pathname === `/api/sessions/${fixture.session.id}/continuation-brief`) {
        await route.fulfill({ json: { text: "[Initial user request]\nFinish the import and verify the results.", estimated_tokens: 320, digest: "fixture" } });
        return;
      }
      if (pathname === `/api/sessions/${fixture.session.id}/continuation-targets`) {
        const provider = String(fixture.session.provider || "claude").toLowerCase();
        const originDeviceId = String(fixture.session.device_id || "laptop");
        const originMachineName =
          String(fixture.session.capabilities?.target_machine_name || originDeviceId);
        const crossMechanism =
          provider === "claude" || provider === "codex" ? "native_fork" : "handoff_brief";
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({
            provider,
            origin_device_id: originDeviceId,
            origin_machine_name: originMachineName,
            targets: [
              {
                device_id: originDeviceId,
                machine_name: originMachineName,
                online: fixture.session.capabilities?.target_machine_online !== false,
                is_origin: true,
                other_providers: provider === "codex" ? ["claude", "pi"] : ["codex", "pi"],
                mechanism: "in_place",
                default_cwd: fixture.session.cwd || "/Users/example/git/formula-lab",
                workspaces: [fixture.session.cwd || "/Users/example/git/formula-lab"],
                provider_available: fixture.session.capabilities?.target_machine_online !== false,
                unavailable_reason: null,
              },
              {
                device_id: "workstation",
                machine_name: "workstation",
                online: true,
                is_origin: false,
                mechanism: crossMechanism,
                default_cwd: "/home/example/git/formula-lab",
                workspaces: [
                  "/home/example/git/formula-lab",
                  "/home/example/git/longhouse",
                  "/home/example/git/notes",
                ],
                provider_available: true,
                unavailable_reason: null,
              },
            ],
          }),
        });
        return;
      }
      if (pathname === `/api/sessions/${fixture.session.id}/inputs`) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify([
            // The stress scene shows every outbox state the transcript tail
            // renders; other scenes keep the single queued row.
            ...(scene === "session-detail-stress"
              ? [
                  {
                    id: 8999,
                    text: "Run the migration against the staging copy too.",
                    intent: "auto",
                    status: "failed",
                    last_error: "provider rejected the input",
                    created_at: "2026-04-15T16:10:30Z",
                  },
                  {
                    id: 9000,
                    text: "tldr i missed this whole thread?",
                    intent: "auto",
                    status: "delivering",
                    created_at: "2026-04-15T16:10:40Z",
                  },
                ]
              : []),
            {
              id: 9001,
              text: "Tighten the transcript rows first; the side pane can wait.",
              intent: "follow_up",
              status: "queued",
              created_at: "2026-04-15T16:10:50Z",
            },
          ]),
        });
        return;
      }

      // Dynamic-workflow run grouping (WorkflowRunsPanel) — browser-auth timeline routes.
      if (pathname === `${sessionBasePath}/workflows`) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({
            session_id: fixture.session.id,
            workflow_runs: [{ workflow_run_id: "wf_deep_research", agent_count: 18, skill: "deep-research" }],
          }),
        });
        return;
      }

      if (pathname === "/api/timeline/workflows/wf_deep_research") {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({
            workflow_run_id: "wf_deep_research",
            skill: "deep-research",
            parent_session_id: fixture.session.id,
            agent_count: 18,
            agents: Array.from({ length: 18 }, (_v, i) => ({
              thread_id: `t-${i}`,
              session_id: fixture.session.id,
              is_primary: false,
              branch_kind: "subagent",
              agent_id: `a${(i + 1).toString(16).padStart(15, "0")}`,
              attribution_agent: "workflow-subagent",
              attribution_skill: "deep-research",
              source_path: null,
            })),
          }),
        });
        return;
      }

      if (
        scene === "session-parked-close" &&
        pathname === "/api/timeline/machines/device-cinder/models"
      ) {
        await route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({
            device_id: "cinder",
            providers: [{
              provider: "claude",
              default: null,
              models: [{ model: "claude-sonnet-4-5", label: "sonnet 4.5", source: "history", device_id: "cinder", last_used_at: "2026-04-15T14:12:00Z" }],
            }],
          }),
        });
        return;
      }
      await sealOrFallback(route, scene, pathname);
    });
    return;
  }

  if (IMPORT_SCENES.includes(scene)) {
    const fleet = buildMachinesFleetFixture();
    const timeline = buildTimelineCardStressFixture();
    const importStatus = buildImportStatusFixture(scene as ImportScene);
    const json = (body: unknown) => ({ status: 200, contentType: "application/json", body: JSON.stringify(body) });
    await context.route(`${appOrigin}/api/**`, async (route) => {
      const pathname = new URL(route.request().url()).pathname;
      if (pathname === "/api/timeline/machines/import-status") return route.fulfill(json(importStatus));
      if (pathname === "/api/timeline/machines") return route.fulfill(json(fleet.directory));
      if (pathname === "/api/timeline/machines/summary") return route.fulfill(json(fleet.summary));
      if (pathname === "/api/timeline/sessions") return route.fulfill(json(timeline.sessions));
      if (pathname === "/api/timeline/filters") return route.fulfill(json(timeline.filters));
      if (pathname === "/api/timeline/sessions/stream" || pathname === "/api/timeline/machines/stream") {
        return route.fulfill({ status: 204, body: "" });
      }
      await sealOrFallback(route, scene, pathname);
    });
    return;
  }

  if (MACHINES_SCENES.includes(scene)) {
    const fleet = buildMachinesFleetFixture();
    const json = (body: unknown) => ({ status: 200, contentType: "application/json", body: JSON.stringify(body) });
    await context.route(`${appOrigin}/api/**`, async (route) => {
      const pathname = new URL(route.request().url()).pathname;
      if (pathname === "/api/timeline/machines") return route.fulfill(json(fleet.directory));
      if (pathname === "/api/timeline/machines/summary") {
        if (scene === "machines-unavailable") {
          return route.fulfill({ status: 503, contentType: "application/json", body: JSON.stringify({ detail: { code: "catalog_unavailable", message: "The session catalog is restarting." } }) });
        }
        return route.fulfill(json(fleet.summary));
      }
      await sealOrFallback(route, scene, pathname);
    });
    return;
  }

  if (scene === SYNC_STOPPED_SCENE) {
    const firstRun = buildFirstRunMachineFixture();
    const stopped = buildSyncStoppedMachinesFixture(SYNC_STOPPED_MACHINE);
    const sessions = {
      ...firstRun.sessions,
      sessions: firstRun.sessions.sessions.map((card) => ({ ...card, head: { ...card.head, device_id: SYNC_STOPPED_MACHINE } })),
    };
    const json = (body: unknown) => ({ status: 200, contentType: "application/json", body: JSON.stringify(body) });
    await context.route(`${appOrigin}/api/**`, async (route) => {
      const pathname = new URL(route.request().url()).pathname;
      if (pathname === "/api/timeline/sessions") return route.fulfill(json(sessions));
      if (pathname === "/api/timeline/filters") return route.fulfill(json({ ...firstRun.filters, machines: [SYNC_STOPPED_MACHINE] }));
      if (pathname === "/api/timeline/machines") return route.fulfill(json(stopped.directory));
      if (pathname === "/api/timeline/machines/summary") return route.fulfill(json(stopped.summary));
      if (pathname === "/api/timeline/machines/import-status") {
        return route.fulfill(json({ generated_at: new Date(FIRST_RUN_NOW).toISOString(), active: false, machines: [], indexing: null }));
      }
      if (pathname === "/api/timeline/sessions/stream" || pathname === "/api/timeline/machines/stream") {
        return route.fulfill({ status: 204, body: "" });
      }
      await sealOrFallback(route, scene, pathname);
    });
    return;
  }

  if (scene === FIRST_RUN_MACHINE_SCENE || scene === LOGIN_SCENE || scene === "first-import" || scene === "first-ready") {
    const firstRun = buildFirstRunMachineFixture();
    const json = (body: unknown) => ({ status: 200, contentType: "application/json", body: JSON.stringify(body) });
    await context.route(`${appOrigin}/api/**`, async (route) => {
      const pathname = new URL(route.request().url()).pathname;
      if (scene === LOGIN_SCENE) {
        // Signed out, password auth only: what a self-hosted Runtime Host serves
        // a browser with no session. A refused refresh means "no session", not "down".
        if (pathname === "/api/auth/status") return route.fulfill(json({ authenticated: false, user: null }));
        if (pathname === "/api/auth/methods") return route.fulfill(json({ google: false, password: true, sso: false, sso_url: null }));
      } else {
        if (scene === "first-import" || scene === "first-ready") {
          const machine = firstRun.machines.machines[0];
          if (pathname === `/api/timeline/machines/${machine.device_id}/models`) {
            return route.fulfill(json({ device_id: machine.device_id, providers: [] }));
          }
          if (pathname === `/api/timeline/machines/${machine.device_id}/workspaces`) {
            return route.fulfill(json({ device_id: machine.device_id, workspaces: [] }));
          }
          if (pathname === "/api/timeline/sessions") {
            return route.fulfill(json({ ...firstRun.sessions, sessions: [], total: 0, has_real_sessions: false }));
          }
          if (pathname === "/api/timeline/machines/import-status") {
            const active = scene === "first-import";
            return route.fulfill(json({
              active, generated_at: new Date(FIRST_RUN_NOW).toISOString(),
              machines: [{
                device_id: machine.device_id, machine_name: machine.machine_name,
                state: active ? "discovering" : "current", sessions_found: active ? 128 : 0, sessions_shipped: 0,
              }],
            }));
          }
        }
        if (pathname === "/api/timeline/sessions") return route.fulfill(json(firstRun.sessions));
        if (pathname === "/api/timeline/filters") return route.fulfill(json(firstRun.filters));
        if (pathname === "/api/timeline/machines") return route.fulfill(json(firstRun.machines));
        if (pathname === "/api/timeline/machines/summary") return route.fulfill(json(buildFirstRunMachinesSummary(firstRun.machines)));
        if (pathname === "/api/timeline/sessions/stream") return route.fulfill({ status: 204, body: "" });
        if (pathname === "/api/timeline/machines/stream") return route.fulfill({ status: 204, body: "" });
      }
      await sealOrFallback(route, scene, pathname);
    });
    return;
  }

  if (scene === PROVIDER_SUPPORT_SCENE) {
    await context.route(`${appOrigin}/api/**`, async (route) => {
      await sealOrFallback(route, scene, new URL(route.request().url()).pathname);
    });
    return;
  }

  const fixture = scene === "timeline-hearth" ? buildTimelineHearthFixture() : buildTimelineCardStressFixture();
  const hostLinkState: HostLinkFixtureState | null =
    scene === "host-link-updating"
      ? "updating"
      : scene === "host-link-slow-update"
        ? "slow_update"
        : scene === "host-link-reload"
          ? "reload"
          : null;
  const hostLinkFixture = hostLinkState ? buildHostLinkFixture(hostLinkState) : null;
  // The hearth scene streams: each EventSource reconnect gets the next batch
  // of growing counts, so the fires see real tool/reply/prompt deltas.
  let hearthBatch = 0;

  await context.route(`${appOrigin}/api/**`, async (route) => {
    const requestUrl = new URL(route.request().url());
    const pathname = requestUrl.pathname;

    if (hostLinkFixture && pathname === "/api/health") {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify(hostLinkFixture.health),
      });
      return;
    }
    if (
      hostLinkFixture &&
      /^\/api\/timeline\/sessions\/[^/]+\/(workspace|transcript)$/.test(pathname)
    ) {
      await route.fulfill({
        status: 404,
        contentType: "application/json",
        body: "{}",
      });
      return;
    }
    if ((scene === FIRST_RUN_SCENE || scene === "device-approved") && pathname === "/api/timeline/sessions") {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({ ...fixture.sessions, sessions: [], total: 0, has_real_sessions: false }),
      });
      return;
    }

    if (DEVICES_SCENES.includes(scene) && pathname === "/api/devices/tokens") {
      const token = (id: string, device_id: string, created_at: string, last_used_at: string | null, revoked_at: string | null = null) => ({
        id,
        device_id,
        created_at,
        last_used_at,
        revoked_at,
        is_valid: revoked_at === null,
      });
      const tokens = [
        token("11111111-1111-4111-8111-111111111111", "work-macbook", "2026-04-15T09:00:00Z", "2026-04-15T16:00:00Z"),
        token("22222222-2222-4222-8222-222222222222", "work-macbook", "2026-04-10T09:00:00Z", "2026-04-12T10:00:00Z"),
        token("33333333-3333-4333-8333-333333333333", "old-thinkpad", "2026-03-01T09:00:00Z", "2026-03-20T10:00:00Z", "2026-03-21T10:00:00Z"),
      ];
      await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ tokens, total: tokens.length }) });
      return;
    }

    if ((scene === FIRST_RUN_SCENE || scene === "device-approved") && pathname === "/api/timeline/machines") {
      await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ machines: [] }) });
      return;
    }

    if (scene === FIRST_RUN_SCENE && pathname === "/api/timeline/machines/summary") {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({ generated_at: new Date(FIRST_RUN_NOW).toISOString(), days: 14, utc_offset_minutes: 0, first_day: "2026-04-02", last_day: "2026-04-15", machines: [] }),
      });
      return;
    }

    // A restart: the catalog answers 503 with Retry-After until the scene says it is back.
    if (scene === "timeline-catching-up" && pathname === "/api/timeline/sessions" && catchingUpScene.down) {
      await route.fulfill({
        status: 503,
        contentType: "application/json",
        headers: { "Retry-After": "2" },
        body: JSON.stringify({
          detail: { code: "catalog_unavailable", message: "Catalog read is temporarily unavailable.", retryable: true },
        }),
      });
      return;
    }

    // The page a one-session catalog overflow used to produce (2026-10-06).
    if (scene === "timeline-error" && pathname === "/api/timeline/sessions") {
      await route.fulfill({
        status: 503,
        contentType: "application/json",
        body: JSON.stringify({
          detail: {
            code: "shadow_fact_head_limit_exceeded",
            message: "Canonical session facts exceed the bounded timeline projection limit.",
          },
        }),
      });
      return;
    }

    if (LANDING_TIMELINE_SCENES.includes(scene)) {
      if (pathname === "/api/timeline/machines/import-status") {
        return route.fulfill({ json: { generated_at: new Date(FIRST_RUN_NOW).toISOString(), active: false, machines: [], indexing: null } });
      }
      if (pathname === "/api/timeline/machines") {
        const template = buildMachinesFleetFixture().directory.machines[0];
        const machines = ["macbook", "devbox", "studio", "homelab"].map((name) => ({
          ...template, device_id: `device-${name}`, machine_name: name,
        }));
        return route.fulfill({ json: { machines } });
      }
    }

    if (pathname === "/api/timeline/sessions") {
      const sessions = LANDING_TIMELINE_SCENES.includes(scene)
        ? buildLandingTimelineFixture(requestUrl.searchParams.get("query") ?? "", showcase?.beforeFollowUp).sessions
        : fixture.sessions;
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify(sessions),
      });
      return;
    }

    if (pathname === "/api/timeline/filters") {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify(
          LANDING_TIMELINE_SCENES.includes(scene) ? buildLandingTimelineFixture().filters : fixture.filters,
        ),
      });
      return;
    }

    if (hostLinkFixture && pathname === "/api/timeline/sessions/stream") {
      const frames = [
        `event: connected\ndata: ${JSON.stringify(hostLinkFixture.connected)}\n\n`,
        ...(hostLinkFixture.lifecycle
          ? [
              `event: host_lifecycle\ndata: ${JSON.stringify(hostLinkFixture.lifecycle)}\n\n`,
            ]
          : []),
      ];
      await route.fulfill({
        status: 200,
        headers: { "content-type": "text/event-stream", "cache-control": "no-cache" },
        body: frames.join(""),
      });
      return;
    }
    if (pathname === "/api/timeline/sessions/stream" && scene === "timeline-hearth") {
      await route.fulfill({
        status: 200,
        headers: { "content-type": "text/event-stream", "cache-control": "no-cache" },
        body: buildTimelineHearthStreamBatch(hearthBatch++),
      });
      return;
    }

    if (pathname === "/api/timeline/sessions/stream") {
      await route.fulfill({
        status: 204,
        body: "",
      });
      return;
    }

    if (scene === "launch-unavailable" && pathname.endsWith("/providers/codex/sign-in")) {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({
          attempt_id: "fixture-attempt",
          provider: "codex",
          flow: "device_code",
          verification_url: "https://auth.openai.com/codex/device",
          user_code: "VWSN-8F9KZ",
          prerequisite: "Enable device code authorization in ChatGPT > Settings > Security first.",
          expires_in_secs: 900,
        }),
      });
      return;
    }

    if (scene === "launch-no-machines" && pathname === "/api/timeline/machines") {
      await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ machines: [] }) });
      return;
    }

    if (scene === "launch-unavailable" && pathname === "/api/timeline/machines") {
      await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(LAUNCH_UNAVAILABLE_MACHINES) });
      return;
    }

    if (scene === "launch-unavailable" && pathname.startsWith("/api/timeline/machines/") && pathname.endsWith("/workspaces")) {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({
          device_id: "workbench",
          workspaces: [{ path: "/Users/you/git/longhouse", label: "longhouse", git_repo: null, last_used_at: null, session_count: 3 }],
        }),
      });
      return;
    }

    if (scene === "new-session-input-error" && pathname === "/api/sessions/console" && route.request().method() === "POST") {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({ session_id: "s-err-1", thread_id: "t-err-1", created: true }),
      });
      return;
    }

    if (scene === "new-session-input-error" && pathname === "/api/sessions/s-err-1/input" && route.request().method() === "POST") {
      await route.fulfill({
        status: 422,
        contentType: "application/json",
        body: JSON.stringify({ detail: "text: String should have at most 200000 characters" }),
      });
      return;
    }

    if (LAUNCH_MODEL_SCENES.includes(scene) && pathname === "/api/timeline/machines") {
      await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(LAUNCH_SIGNED_OUT_SCENES.includes(scene) ? LAUNCH_SIGNED_OUT_MACHINES : LAUNCH_MODEL_PICKER_MACHINES) });
      return;
    }

    if (scene === "launch-agent-signin" && pathname.endsWith("/sign-in")) {
      const attempt = {
        attempt_id: "attempt-1", provider: "opencode", flow: "paste_code", user_code: null, prerequisite: null,
        verification_url: "https://example.com/oauth/authorize", expires_in_secs: 900,
      };
      await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(attempt) });
      return;
    }

    if (LAUNCH_MODEL_SCENES.includes(scene) && pathname.startsWith("/api/timeline/machines/") && pathname.endsWith("/workspaces")) {
      const workspaces =
        scene === "launch-workspace-picker"
          ? [
              { path: "~", label: "Home", git_repo: null, git_branch: null, last_used_at: null, session_count: 2 },
              { path: "/Users/you/git/g55", label: "~/git/g55", git_repo: "git@github.com:cipher982/g55.git", git_branch: "main", last_used_at: null, session_count: 9 },
              {
                path: "/Volumes/devcache/wt/longhouse-session-qualification",
                label: "/Volumes/devcache/wt/longhouse-session-qualification",
                git_repo: "git@github.com:cipher982/longhouse-session-qualification.git",
                git_branch: "feat/session-state-qualification",
                last_used_at: null,
                session_count: 4,
              },
              { path: "/Users/you/git/zerg", label: "~/git/zerg", git_repo: null, git_branch: null, last_used_at: null, session_count: 6 },
              { path: "/Users/you/git/me", label: "~/git/me", git_repo: "git@github.com:cipher982/me.git", git_branch: "main", last_used_at: null, session_count: 5 },
              { path: "/Users/you/git/zerg/longhouse", label: "~/git/zerg/longhouse", git_repo: "git@github.com:cipher982/longhouse.git", git_branch: "main", last_used_at: null, session_count: 22, device_id: "cinder" },
              { path: "/Users/you/git/sauron", label: "~/git/sauron", git_repo: "git@github.com:cipher982/sauron.git", git_branch: "main", last_used_at: null, session_count: 3 },
              ...["hatch", "glasses", "website", "driving"].map((name) => ({
                path: `/Users/you/git/${name}`, label: `~/git/${name}`, git_repo: null, git_branch: null, last_used_at: null, session_count: 1,
              })),
            ]
          : [{ path: "/Users/you/git/longhouse", label: "longhouse", git_repo: null, last_used_at: null, session_count: 3 }];
      // Folders the workbench lacks, on the laptop that has them.
      const elsewhere =
        scene === "launch-workspace-picker"
          ? [
              { path: "/Users/you/git/zeta", label: "~/git/zeta", git_repo: null, git_branch: null, last_used_at: null, session_count: 14, device_id: "cinder" },
              { path: "/Users/you/git/photos", label: "~/git/photos", git_repo: null, git_branch: null, last_used_at: null, session_count: 2, device_id: "cinder" },
            ]
          : [];
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({
          device_id: "workbench",
          workspaces,
          elsewhere,
        }),
      });
      return;
    }

    if (pathname === "/api/timeline/model-preferences" && route.request().method() === "PUT") {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({ provider: "codex", pinned: [] }),
      });
      return;
    }

    if (LAUNCH_MODEL_SCENES.includes(scene) && pathname.startsWith("/api/timeline/machines/") && pathname.endsWith("/models")) {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({
          device_id: "workbench",
          providers: [{
          provider: "codex",
          multi_provider: false,
          cli_version: "0.179.0",
          catalog_fetched_at: hoursBeforeFixtureNow(0.05),
          supports_refresh: true,
          supports_probe: true,
          // What Codex on the workbench reports from its own files, then history.
          default: { model: "gpt-5.6-luna", label: "GPT-5.6-Luna", effort: "xhigh" },
          recommended_model: "gpt-6.3-astra",
          recommended_effort: "xhigh",
          pinned_models: ["gpt-6.3-astra"],
          default_efforts: ["low", "medium", "high", "xhigh", "max"],
          default_effort: "medium",
          models: [
            { model: "gpt-6.3-astra", label: "GPT-6.3-Astra", source: "machine", device_id: "workbench", last_used_at: hoursBeforeFixtureNow(1), efforts: ["low", "medium", "high", "xhigh", "max"], default_effort: "medium", tier: "primary", pinned: true, description: "Our most capable and intuitive model." },
            { model: "gpt-6.2-sol", label: "GPT-6.2-Sol", source: "machine", device_id: "workbench", last_used_at: null, efforts: ["low", "medium", "high", "xhigh", "max"], default_effort: "medium", tier: "primary", is_new: true },
            { model: "gpt-6.2-astra", label: "GPT-6.2-Astra", source: "machine", device_id: "workbench", last_used_at: null, efforts: ["low", "medium", "high", "xhigh", "max"], default_effort: "medium", tier: "primary" },
            { model: "gpt-6.1-terra", label: "GPT-6.1 Terra", source: "machine", device_id: "workbench", last_used_at: null, efforts: ["low", "medium", "high", "xhigh"], default_effort: "medium", tier: "primary" },
            { model: "gpt-5.6-luna", label: "GPT-5.6-Luna", source: "machine", device_id: "workbench", last_used_at: hoursBeforeFixtureNow(26), efforts: ["low", "medium", "high", "xhigh"], default_effort: "medium", tier: "legacy" },
            { model: "gpt-5.6-sol", label: "gpt 5.6 sol", source: "history", device_id: "workbench", last_used_at: hoursBeforeFixtureNow(48), efforts: ["low", "medium", "high", "xhigh"], default_effort: "medium", tier: "deprecated" },
            { model: "gpt-5.5", label: "gpt 5.5", source: "history", device_id: "cinder", last_used_at: hoursBeforeFixtureNow(24 * 5), efforts: ["low", "medium", "high"], default_effort: "medium", tier: "legacy" },
          ],
          }],
        }),
      });
      return;
    }

    await sealOrFallback(route, scene, pathname);
  });
}

// A remote workbench where OMP can run but Claude and Codex are signed out:
// the launcher must offer only OMP and say what to fix for the others.
const LAUNCH_UNAVAILABLE_MACHINES = {
  machines: [
    {
      device_id: "workbench",
      machine_name: "workbench",
      online: true,
      control_channel_status: "connected",
      supports: ["claude.turn_start", "codex.turn_start", "omp.turn_start", "claude.sign_in", "codex.sign_in"],
      control_operations_by_provider: { claude: ["turn_start"], codex: ["turn_start"], omp: ["turn_start"] },
      last_seen_at: "2026-04-15T16:11:00Z",
      connected_since: "2026-04-15T12:00:00Z",
      engine_build: "fixture",
      launch: {
        blocked_by: null,
        providers: [{ provider: "omp" }],
        default_provider: "omp",
        unavailable_providers: [
          { provider: "claude", reason: "not_authenticated", remediation: "Signed out on this machine" },
          { provider: "codex", reason: "not_authenticated", remediation: "Signed out on this machine" },
        ],
      },
      provider_readiness: {
        claude: { state: "not_authenticated", remediation: "Signed out on this machine" },
        codex: { state: "not_authenticated", remediation: "Signed out on this machine" },
        omp: { state: "unknown" },
      },
    },
  ],
};

// A launchable machine so the launch sheet renders its happy path, including
// the Model row: the coding agent is chosen here, and the model is either the
// provider's own default or one of the ids this machine last ran for it.
// Recency is the whole point of that row, so the timestamps are derived from
// the clock the capture freezes the page at (see fixtureNowIso) rather than
// from real time -- real "now" sits months in the future of that clock, which
// rendered every row as an absolute date instead of "2 hours ago".
const LAUNCH_FIXTURE_NOW = Date.parse("2026-04-15T16:12:00Z");
const hoursBeforeFixtureNow = (hours: number): string => new Date(LAUNCH_FIXTURE_NOW - hours * 3_600_000).toISOString();

const LAUNCH_MODEL_PICKER_MACHINES = {
  machines: [
    {
      device_id: "workbench",
      machine_name: "workbench",
      online: true,
      control_channel_status: "connected",
      supports: ["codex.turn_start", "claude.turn_start"],
      control_operations_by_provider: { codex: ["turn_start"], claude: ["turn_start"] },
      last_seen_at: "2026-04-15T16:11:00Z",
      connected_since: "2026-04-15T12:00:00Z",
      engine_build: "fixture",
      launch: {
        blocked_by: null,
        providers: [{ provider: "codex" }, { provider: "claude" }],
        default_provider: "codex",
        unavailable_providers: [],
      },
      provider_readiness: {
        codex: { state: "ready" },
        claude: { state: "ready" },
      },
    },
  ],
};

// The same machine with one agent refused last time and one signed out: its row under the box moves the
// chips up, which leaves their menus the least room. The laptop beside it has
// folders the workbench lacks.
const LAUNCH_SIGNED_OUT_MACHINES = {
  machines: LAUNCH_MODEL_PICKER_MACHINES.machines.flatMap((machine) => [
    {
      ...machine,
      supports: [...machine.supports, "claude.sign_in", "opencode.sign_in"],
      launch: {
        ...machine.launch,
        is_default: true,
        unavailable_providers: [
          { provider: "claude", reason: "auth_failed", remediation: "Login refused last time" },
          { provider: "opencode", reason: "not_authenticated", remediation: "Signed out on this machine" },
        ],
      },
    },
    { ...machine, device_id: "cinder", machine_name: "cinder" },
  ]),
};

/**
 * Landing scenes publish images, so no request may reach a real server: the
 * dev proxy would forward it to the operator's own instance and leak real
 * account data (initials, admin tabs) into marketing assets. Unmocked API
 * calls get an empty 404 and are logged so the fixture can cover them.
 */
const LANDING_APP_SHELL: Record<string, unknown> = {
  // A generic, non-admin viewer so no operator identity or admin tab shows.
  "/api/auth/status": {
    authenticated: true,
    user: {
      id: 1,
      email: "sam@example.com",
      display_name: "Sam Rivera",
      avatar_url: null,
      is_active: true,
      created_at: "2026-03-01T12:00:00Z",
      role: "USER",
    },
  },
  "/api/auth/methods": { google: false, password: false, sso: false, sso_url: null },
  "/api/health": { status: "healthy" },
};

/** Fixture API calls no scene answered. Printed at the end so a missing mock is loud. */
const unmockedCalls = new Set<string>();

async function sealOrFallback(route: Route, scene: SceneName, pathname: string): Promise<void> {
  // Fixture scenes are sealed: nothing reaches the dev proxy, which forwards
  // to a real Runtime Host with this machine's device token.
  if (pathname in LANDING_APP_SHELL) {
    await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(LANDING_APP_SHELL[pathname]) });
    return;
  }
  // App chrome every fixture page polls; landing scenes keep their own (404) frames.
  if (!LANDING_SCENES.includes(scene) && scene !== FIRST_RUN_SCENE) {
    if (pathname === "/api/users/me/client-presence") {
      await route.fulfill({ status: 204, body: "" });
      return;
    }
    // The nav's machine count reads the directory on every page.
    if (pathname === "/api/timeline/machines") {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({ machines: buildMachinesFleetFixture().directory.machines.slice(0, 2) }),
      });
      return;
    }
    // The pushed directory: fixtures hold the REST read still, so no stream.
    if (pathname === "/api/timeline/machines/stream") {
      await route.fulfill({ status: 204, body: "" });
      return;
    }
    if (pathname === "/api/speed") {
      await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(SPEED_FIXTURE) });
      return;
    }
    const subagents = pathname.match(/^\/api\/timeline\/sessions\/([^/]+)\/subagents$/);
    if (subagents) {
      await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ session_id: subagents[1], children: [] }) });
      return;
    }
  }
  const call = `${route.request().method()} ${pathname}`;
  unmockedCalls.add(`[${scene}] ${call}`);
  if (LANDING_SCENES.includes(scene) || scene === FIRST_RUN_SCENE) {
    await route.fulfill({ status: 404, contentType: "application/json", body: "{}" });
    return;
  }
  console.log(`  [${scene}] UNMOCKED ${call} -> 503 (fixture scenes never reach a real host)`);
  await route.fulfill({ status: 503, contentType: "application/json", body: JSON.stringify({ detail: `ui-capture: no fixture for ${call}` }) });
}

async function installScenePageOverrides(page: Page, scene: SceneName, pageName: PageName): Promise<void> {

  if (!sceneUsesMockApi(scene)) {
    return;
  }

  if (!HOST_LINK_SCENES.includes(scene)) {
    const fixtureNowIso = SESSION_DETAIL_SCENES.includes(scene)
      ? SESSION_DETAIL_STRESS_NOW
      : new Date(FIRST_RUN_NOW).toISOString();
    await page.addInitScript((nowIso) => {
      const fixtureNow = Date.parse(nowIso);
      Date.now = () => fixtureNow;
    }, fixtureNowIso);
  }

  if (scene === "session-input-outbox") {
    await page.addInitScript((sessionId) => {
      const clientRequestId = "web-ui-retry-proof";
      window.localStorage.setItem(
        `longhouse:session-input:${sessionId}:${clientRequestId}`,
        JSON.stringify({
          sessionId,
          text: "Retry this image input",
          intent: "auto",
          clientRequestId,
          model: "gpt-5.6-luna",
          attachments: [],
          createdAt: Date.now(),
        }),
      );
      const sentRequestId = "web-ui-sent-summary-proof";
      window.localStorage.setItem(
        `longhouse:session-input:${sessionId}:${sentRequestId}`,
        JSON.stringify({
          sessionId,
          text: "Image delivered; waiting for its transcript echo.",
          intent: "auto",
          clientRequestId: sentRequestId,
          model: "gpt-5.6-luna",
          attachments: [
            { filename: "reference.png", type: "image/png", size: 123 },
          ],
          createdAt: Date.now(),
          deliveryConfirmed: true,
        }),
      );
      // An image send this browser still holds the bytes for (IndexedDB),
      // whose server receipt is stuck delivering (see the /inputs route).
      const imageRequestId = "web-ui-orphan-image";
      const imageKey = `longhouse:session-input:${sessionId}:${imageRequestId}`;
      window.localStorage.setItem(
        imageKey,
        JSON.stringify({
          sessionId,
          text: "something broke sending you a message?",
          intent: "auto",
          clientRequestId: imageRequestId,
          model: null,
          attachments: [{ filename: "image.png", type: "image/png", size: 68 }],
          createdAt: Date.now(),
        }),
      );
      const open = indexedDB.open("longhouse-input-outbox", 1);
      open.onupgradeneeded = () => open.result.createObjectStore("payloads");
      open.onsuccess = () => {
        open.result
          .transaction("payloads", "readwrite")
          .objectStore("payloads")
          .put(
            {
              attachments: [
                {
                  filename: "image.png",
                  blob: new Blob([new Uint8Array([137, 80, 78, 71])], { type: "image/png" }),
                },
              ],
            },
            imageKey,
          );
      };
    }, SESSION_DETAIL_STRESS_SESSION_ID);
  }

  if (scene === LOGIN_SCENE) {
    // Without a backend /config.js the dev server reads as auth-disabled and
    // /login redirects to the timeline; say this is a host that requires sign-in.
    await page.addInitScript(() => {
      (window as unknown as { __APP_MODE__?: string }).__APP_MODE__ = "production";
    });
  }

  if (scene === DEMO_SHELL_SCENE) {
    await page.addInitScript(() => {
      (window as unknown as { __APP_MODE__?: string }).__APP_MODE__ = "demo";
    });
  }

  if (
    scene === "timeline-card-stress" ||
    scene === "timeline-error" ||
    scene === "timeline-catching-up" ||
    scene === "launch-unavailable" ||
    scene === "launch-no-machines" ||
    scene === FIRST_RUN_SCENE ||
    scene === FIRST_RUN_MACHINE_SCENE ||
    scene === "first-import" || scene === "first-ready" ||
    scene === SYNC_STOPPED_SCENE ||
    LANDING_TIMELINE_SCENES.includes(scene)
  ) {
    await page.addInitScript(() => {
      Object.defineProperty(window, "EventSource", {
        configurable: true,
        value: undefined,
      });
    });
  }
}

// The launch sheet is a lazily loaded route (NewSessionPage) behind a click. Log
// how long it takes to appear so a slow runner shows up in the capture log
// before it turns into a timeout.
async function openLaunchSheet(page: Page, readySelector: string): Promise<void> {
  const clicked = Date.now();
  await page.click("[data-testid='sessions-start-session']");
  await page.waitForSelector(readySelector, { timeout: LAUNCH_SHEET_TIMEOUT_MS });
  console.log(`  launch sheet visible ${Date.now() - clicked} ms after the click`);
}

async function captureBundle(
  _context: BrowserContext,
  page: Page,
  pageName: PageName,
  outputDir: string,
  baseUrl: string,
  scene: SceneName,
  frameName: string = pageName,
  probe: string[] = [],
  wheelMap = false,
  cssVariant: string | null = null,
  actions: string[] = [],
  sweep = false,
): Promise<CaptureResult> {
  const query = scene === "device-approved" ? "?connected=1" : scene === "landing-search" ? `?query=${encodeURIComponent(LANDING_SEARCH_QUERY)}` : "";
  // The first-run fixture's only machine is alex-macbook, not cinder.
  const pagePath =
    pageName === "machine-detail" && scene === FIRST_RUN_MACHINE_SCENE
      ? "/machines/alex-macbook"
      : pageName === "machine-detail" && scene === SYNC_STOPPED_SCENE
        ? `/machines/${SYNC_STOPPED_MACHINE}`
        : PAGE_DEFINITIONS[pageName].path;
  const url = `${baseUrl}${pagePath}${query}`;
  console.log(`  Navigating to ${url}...`);

  await installScenePageOverrides(page, scene, pageName);
  if (scene === "host-link-reload") {
    await page.route("**/assets/fixture-current.css", (route) =>
      route.fulfill({ status: 200, contentType: "text/css", body: "" }),
    );
    await page.route(url, async (route) => {
      const response = await route.fetch();
      const body = (await response.text()).replace(
        "</head>",
        '<link rel="stylesheet" href="/assets/fixture-current.css"></head>',
      );
      await route.fulfill({ response, body });
    });
  }
  // HEARTH_NO_WEBGL=1 renders the fires' static fallback glyphs.
  if (process.env.HEARTH_NO_WEBGL === "1") {
    await page.addInitScript(() => {
      Object.defineProperty(window, "WebGL2RenderingContext", { configurable: true, value: undefined });
    });
  }
  await page.goto(url);

  // `data-ready` allows interaction; an opted-in screenshot gate must also settle.
  let hasReadinessMarker = false;
  try {
    await page.waitForSelector("body[data-screenshot-ready], body[data-ready='true']", { timeout: 5000 });
    hasReadinessMarker = true;
  } catch {
    await page.waitForLoadState("networkidle", { timeout: 10000 });
  }
  if (hasReadinessMarker) {
    const screenshotGate = (await page.locator("body[data-screenshot-ready]").count()) > 0;
    await page.waitForSelector(
      screenshotGate ? "body[data-screenshot-ready='true']" : "body[data-ready='true']",
      { timeout: screenshotGate ? 12_000 : 15_000 }, // 12s is ~2.8x the observed 4.27s cold summary request.
    );
  }
  if (HOST_LINK_SCENES.includes(scene)) {
    const expectedState =
      scene === "host-link-updating"
        ? "updating"
        : scene === "host-link-slow-update"
          ? "slow_update"
          : "reload";
    await page.locator(
      `[data-testid="host-link-banner"][data-state="${expectedState}"]`,
    ).waitFor({ state: "visible", timeout: 6_000 });
  }

  if (scene === "session-wake-origin") {
    const wakeRow = page.locator(
      '[data-testid="session-provider-notification"][data-origin="wake"]',
    );
    await wakeRow.waitFor({ state: "visible", timeout: 10_000 });
    await wakeRow.scrollIntoViewIfNeeded();
  }
  if (scene === "session-send-starting" || scene === "session-send-offline") {
    const sendRow = page.locator('[data-testid="session-outbox-row"]', {
      hasText: "Fix the login test",
    });
    await sendRow.waitFor({ state: "visible", timeout: 10_000 });
    await sendRow.scrollIntoViewIfNeeded();
  }
  if (scene === "session-send-goal-reply") {
    const goalRow = page.locator('[data-testid="session-outbox-row"]', { hasText: "/goal" });
    await goalRow.waitFor({ state: "visible", timeout: 10_000 });
    await goalRow.scrollIntoViewIfNeeded();
  }
  if (scene === "session-unrecorded-inputs") {
    // Frame the steer placed mid-transcript, with the rows around it.
    const steerRow = page.locator('[data-testid="session-outbox-row"]', {
      hasText: "TLDR: what is each phase generating",
    });
    await steerRow.waitFor({ state: "visible", timeout: 10_000 });
    await steerRow.scrollIntoViewIfNeeded();
  }
  if (scene === "session-parked-close") {
    const closeRow = page
      .locator('[data-testid="session-provider-notification"][data-origin="longhouse"]')
      .last();
    await closeRow.waitFor({ state: "visible", timeout: 10_000 });
    await page.locator("[data-testid='session-background-work-toggle']").waitFor({ state: "visible", timeout: 10_000 });
    await closeRow.scrollIntoViewIfNeeded();
  }

  if (scene === DEVICES_REVOKE_SCENE) {
    await page.click("text=Revoke machine >> nth=0");
    await page.waitForSelector("[data-testid='confirm-dialog']", { timeout: 5000 });
  }

  if (scene === FIRST_RUN_SCENE && pageName === "machines") {
    await page.click("[data-testid='machines-connect-first-button']");
    await page.waitForSelector("[data-testid='connect-machine-command'], [data-testid='connect-machine-address']", { timeout: 5000 });
  }

  if (scene === PROVIDER_SUPPORT_SCENE) {
    await page.waitForSelector("#providers .landing-provider-capability", { timeout: 5000 });
    await page.evaluate("document.getElementById('providers').scrollIntoView()");
  }

  // A host with sessions but no enrolled machine: the launch sheet explains
  // how to connect one.
  if (scene === "launch-no-machines") {
    await openLaunchSheet(page, "[data-testid='launch-no-machines']");
  }

  if (scene === "launch-unavailable") {
    // Picking a signed-out agent from the menu starts its sign-in under the form.
    await openLaunchSheet(page, "[data-testid='launch-provider-select']");
    await page.click("[data-testid='launch-provider-select'] summary");
    await page.click("[data-testid='launch-provider-codex']");
    await page.waitForSelector("[data-testid='launch-signin-panel-codex']", { timeout: 5000 });
  }

  // Open the launch sheet and expand its Model row so the frame carries the
  // machine's named default, its own model list and history.
  if (scene === "launch-model-picker") {
    await openLaunchSheet(page, "[data-testid='launch-model-select']");
    await page.click("[data-testid='launch-model-select'] summary");
    await page.waitForSelector("[data-testid='launch-model-select-input']", { timeout: 5000 });
  }

  // Same sheet with a model actually chosen, so the collapsed row's caption
  // and value are both visible rather than assumed.
  if (scene === "launch-model-picked") {
    await openLaunchSheet(page, "[data-testid='launch-model-select']");
    await page.click("[data-testid='launch-model-select'] summary");
    await page.getByRole("option", { name: /gpt-6\.2-sol/i }).first().click();
    await page.getByRole("dialog", { name: "Model" }).getByRole("button", { name: "Done", exact: true }).click();
  }

  // A search fragment should offer the matching model without a custom id warning.
  if (scene === "launch-model-search") {
    await openLaunchSheet(page, "[data-testid='launch-model-select']");
    await page.click("[data-testid='launch-model-select'] summary");
    await page.fill("[data-testid='launch-model-select-input']", "sol");
    await page.getByRole("option", { name: /gpt-6.2-sol/i }).first().waitFor({ timeout: 5000 });
    if (await page.getByTestId("launch-model-select-custom").count()) throw new Error("Unexpected custom model");
  }

  // Long workspace list with a deep worktree path and long branch name so
  // scrolling, search input styling and single-line truncation are visible.
  if (scene === "launch-workspace-picker") {
    await openLaunchSheet(page, "[data-testid='launch-workspace-select']");
    await page.click("[data-testid='launch-workspace-select'] summary");
    await page.waitForSelector("[data-testid='launch-workspace-search']", { timeout: 5000 });
  }

  // An agent signed out on this machine: in the menu, then picked.
  if (scene === "launch-agent-picker" || scene === "launch-agent-signin") {
    await openLaunchSheet(page, "[data-testid='launch-provider-select']");
    await page.click("[data-testid='launch-provider-select'] summary");
    const row = page.getByTestId("launch-provider-opencode");
    await row.waitFor({ timeout: 5000 });
    if (scene === "launch-agent-signin") {
      await row.click();
      await page.getByTestId("launch-signin-panel-opencode").waitFor({ timeout: 5000 });
    }
  }

  // A failed Console run: the recovery row, then the picker it opens.
  if (scene === "session-console-model-failed") {
    await page.waitForSelector("[data-testid='session-model-recovery-action']", { timeout: 10000 });
    await page.click("[data-testid='session-model-recovery-action']");
    await page.waitForSelector("[data-testid='session-model-select-input']", { timeout: 5000 });
  }

  if (scene === "new-session-input-error") {
    await page.waitForSelector("[data-testid='launch-prompt']", { timeout: LAUNCH_SHEET_TIMEOUT_MS });
    await page.fill(
      "[data-testid='launch-prompt']",
      "Help me trace why a mid-turn assistant reply disappeared behind the collapsed actions row.",
    );
    await page.click("[data-testid='launch-submit']");
    await page.waitForSelector("[data-testid='launch-first-input-error']", { timeout: 5000 });
  }

  // Inject CSS to kill animations for deterministic screenshots
  await page.addStyleTag({
    content: `
      *, *::before, *::after {
        transition: none !important;
        animation: none !important;
        animation-delay: 0s !important;
        animation-duration: 0s !important;
        caret-color: transparent !important;
      }
    `,
  });

  if (cssVariant) {
    await page.addStyleTag({ content: readFileSync(cssVariantPath(cssVariant), "utf-8") });
  }

  if (IMPORT_SCENES.includes(scene)) {
    await page.waitForSelector("[data-testid='import-panel']", { timeout: 10_000 });
  }

  // Let CSS apply
  await page.waitForTimeout(100);

  // Let the fires ignite, reach height, and take a few streamed tool batches.
  if (HEARTH_MOTION_SCENES.includes(scene)) {
    await page.waitForTimeout(Number(process.env.HEARTH_WAIT_MS ?? 5000));
    // These scenes exist to show the live fires: a browser that gave the
    // Hearth no WebGL2 float targets would capture the static glyphs instead.
    if (process.env.HEARTH_NO_WEBGL !== "1" && (await page.locator('[data-hearth="gl"]').count()) === 0) {
      throw new Error(`${scene}: no Hearth row is drawn with WebGL (all static glyphs); the browser gave it no WebGL2 float render targets`);
    }
  }

  // The task-streams scene opens the Monitor row and its first traceback.
  if (scene === "session-claude-narration" && frameName.endsWith("-expanded")) {
    const workHeads = page.locator("[data-testid='session-work-row'] button.tl-work__head");
    const count = await workHeads.count();
    for (let index = 0; index < count; index += 1) {
      await workHeads.nth(index).click();
    }
    const firstChildCall = page
      .locator("[data-testid='session-work-row']")
      .last()
      .locator(".tl-work__list [role='button']")
      .first();
    if ((await firstChildCall.count()) > 0) {
      await firstChildCall.click();
    }
  }

  if (scene === "session-task-streams" && frameName.endsWith("-expanded")) {
    await page.locator("[data-testid='session-task-stream'] button.tl-reasoning__head").last().click();
    await page.waitForSelector("[data-testid='session-task-stream-events']", { timeout: 5000 });
    await page.locator("[data-testid='session-task-stream-events'] button.tl-task-stream__line--more").first().click();
  }

  // The second frame of the notices scene: every expandable notice open but
  // the first, so the frame shows an open and a collapsed long one together.
  if (scene === "session-background-notices" && frameName.endsWith("-expanded")) {
    const heads = page.locator("[data-testid='session-provider-notification'] button");
    for (let index = (await heads.count()) - 1; index >= 1; index -= 1) {
      await heads.nth(index).click();
    }
    await page.waitForSelector("[data-testid='session-provider-notification-body']", { timeout: 5000 });
  }

  if (scene === "session-claude-fidelity" && frameName.endsWith("-expanded")) {
    const subagentSummary = page.locator("[data-testid='tool-subagents'] summary");
    if ((await subagentSummary.count()) > 0) {
      await subagentSummary.first().click();
    }
    const taskToggle = page.locator("[data-testid='session-task-notification'] button");
    if ((await taskToggle.count()) > 0) {
      await taskToggle.first().click();
    }
    const backgroundToggle = page.locator("[data-testid='session-background-work-toggle']:not([disabled])");
    if ((await backgroundToggle.count()) > 0) {
      await backgroundToggle.first().click();
      await page.waitForSelector("[data-testid='session-background-work-list']", { timeout: 5000 });
    }
  }

  if (scene === "session-resume" && pageName === "session-detail") {
    await page.getByRole("button", { name: /Show resume command/ }).click();
    await page.getByRole("dialog").waitFor();
  }

  if (scene === "timeline-catching-up") {
    // Rows from the first (healthy) load are written to disk a moment after they land.
    await page.waitForSelector("[data-testid='timeline-inbox']", { timeout: 10_000 });
    await page.waitForTimeout(2_500);
    catchingUpScene.down = true;
    await page.reload();
    await page.waitForSelector("[data-testid='sessions-catching-up']", { timeout: 15_000 });
    await page.waitForTimeout(300);
    await page.screenshot({ path: path.join(outputDir, `${frameName}-1-restarting-cached-rows.png`), fullPage: false });
    console.log("  Screenshot: catalog down, cached rows and calm copy");
    catchingUpScene.down = false;
    await page.waitForSelector("[data-testid='sessions-catching-up']", { state: "detached", timeout: 20_000 });
    await page.waitForTimeout(300);
  }

  for (const step of actions) {
    const separator = step.indexOf(":");
    if (separator === -1) {
      throw new Error(`--action step "${step}" needs a verb: click:<selector>, press:<key>, scroll:<selector>, or drag:<selector>:<dx>[,<dy>]`);
    }
    const verb = step.slice(0, separator);
    const target = step.slice(separator + 1);
    if (verb === "click") {
      await page.click(target);
    } else if (verb === "press") {
      await page.keyboard.press(target);
    } else if (verb === "scroll") {
      await page.locator(target).first().scrollIntoViewIfNeeded();
    } else if (verb === "drag") {
      const lastColon = target.lastIndexOf(":");
      if (lastColon === -1) throw new Error(`drag action "${step}" needs drag:<selector>:<dx>[,<dy>]`);
      const selector = target.slice(0, lastColon);
      const [dxStr, dyStr = "0"] = target.slice(lastColon + 1).split(",");
      const dx = Number(dxStr);
      const dy = Number(dyStr);
      if (!Number.isFinite(dx) || !Number.isFinite(dy)) {
        throw new Error(`drag action "${step}" has invalid offset`);
      }
      const box = await page.locator(selector).first().boundingBox();
      if (!box) throw new Error(`drag selector "${selector}" not found`);
      const startX = box.x + box.width / 2;
      const startY = box.y + box.height / 2;
      await page.mouse.move(startX, startY);
      await page.mouse.down();
      await page.mouse.move(startX + dx, startY + dy, { steps: 10 });
      await page.mouse.up();
    } else {
      throw new Error(`Unknown --action step "${step}"; use click:<selector>, press:<key>, scroll:<selector>, or drag:<selector>:<dx>[,<dy>]`);
    }
    await page.waitForTimeout(150);
  }

  // Capture screenshot
  const screenshotPath = path.join(outputDir, `${frameName}.png`);
  const shotStarted = Date.now();
  await page.screenshot({ path: screenshotPath, fullPage: false });
  console.log(`  Screenshot: ${screenshotPath} (${((Date.now() - shotStarted) / 1000).toFixed(1)}s)`);

  if (probe.length > 0) {
    // Evaluated from a string so esbuild's keepNames helper is not injected.
    const script = `((selectors) => selectors.map((sel) => {
      const el = document.querySelector(sel);
      if (!el) return { selector: sel, found: false };
      const r = el.getBoundingClientRect();
      const c = getComputedStyle(el);
      const pick = ["display", "position", "flex", "flexGrow", "flexShrink", "flexBasis", "width", "maxWidth", "minWidth", "margin", "padding", "justifyContent", "alignItems", "alignSelf", "gap", "gridTemplateColumns", "color", "backgroundColor", "borderColor"];
      const styles = {};
      for (const k of pick) styles[k] = c[k];
      return { selector: sel, found: true, box: { x: Math.round(r.x), y: Math.round(r.y), w: Math.round(r.width), h: Math.round(r.height) }, className: String(el.className).slice(0, 120), styles };
    }))(${JSON.stringify(probe)})`;
    const probed = await page.evaluate(script);
    const probePath = path.join(outputDir, `${frameName}-probe.json`);
    writeFileSync(probePath, JSON.stringify({ viewport: page.viewportSize(), elements: probed }, null, 2));
    console.log(`  Probe: ${probePath}`);
  }

  if (wheelMap) {
    await captureWheelMap(page, outputDir, frameName);
  }

  // Capture accessibility snapshot
  let a11yPath: string | undefined;
  let a11yFormat: A11yFormat = "none";
  try {
    const accessibilitySnapshot =
      (page as unknown as { accessibility?: { snapshot?: () => Promise<unknown> } }).accessibility
        ?.snapshot;
    if (typeof accessibilitySnapshot === "function") {
      const a11yTree = await accessibilitySnapshot();
      a11yPath = path.join(outputDir, `${frameName}-a11y.json`);
      writeFileSync(a11yPath, JSON.stringify(a11yTree, null, 2));
      a11yFormat = "json";
    } else {
      const ariaSnapshot = await page.locator("body").ariaSnapshot();
      a11yPath = path.join(outputDir, `${frameName}-a11y.yml`);
      writeFileSync(a11yPath, `${ariaSnapshot.trimEnd()}\n`);
      a11yFormat = "yaml";
    }
    console.log(`  A11y (${a11yFormat}): ${a11yPath}`);
  } catch (error) {
    const { message } = formatError(error);
    console.warn(`  Warning: a11y snapshot failed: ${message}`);
  }

  let popoverFailures: PopoverFailure[] | undefined;
  if (sweep) {
    // Frames of every opened overlay go next to the report when a failure needs a look.
    const report = await sweepPopovers(
      page,
      process.env.SWEEP_SHOTS === "1" ? path.join(outputDir, `${frameName}-popover`) : undefined,
    );
    const sweepPath = path.join(outputDir, `${frameName}-popovers.json`);
    writeFileSync(sweepPath, JSON.stringify(report, null, 2));
    console.log(
      `  Popovers: ${report.triggers} triggers, ${report.overlaysChecked} overlays checked, ${report.failures.length} failing (${sweepPath})`,
    );
    for (const failure of report.failures) {
      console.log(`    FAIL ${failure.rule}: ${failure.overlay} from ${failure.trigger}: ${failure.detail}`);
    }
    popoverFailures = report.failures;
  }

  return { screenshotPath, a11yPath, a11yFormat, popoverFailures };
}

function getGitInfo(): { sha: string; branch: string; dirty: boolean } {
  try {
    const sha = execSync("git rev-parse --short HEAD", { encoding: "utf-8" }).trim();
    const branch = execSync("git rev-parse --abbrev-ref HEAD", { encoding: "utf-8" }).trim();
    const status = execSync("git status --porcelain", { encoding: "utf-8" });
    return { sha, branch, dirty: status.length > 0 };
  } catch {
    return { sha: "unknown", branch: "unknown", dirty: false };
  }
}

async function main() {
  const opts = parseArgs();
  validateOptions(opts);

  console.log("UI Capture - Debug Bundle Generator");
  console.log("====================================\n");

  // Fixture-backed scenes answer every API call from Playwright routes, so
  // they need only the Vite server; the backend gate is for demo-data scenes.
  if (sceneUsesMockApi(opts.scene)) {
    console.log(`Fixture scene "${opts.scene}": API answered by Playwright routes, no backend needed`);
  } else if (await checkDevRunning(opts.backendUrl)) {
    console.log(`Backend healthy at ${opts.backendUrl}`);
  } else {
    console.error(`Scene "${opts.scene}" needs the backend, and nothing answers at ${opts.backendUrl}/api/health`);
    console.error("Start it with: make dev-demo   (or make dev, then re-run)");
    process.exit(1);
  }

  const stopFrontend = await ensureFrontend(opts.baseUrl);

  const pagesToCapture = getPagesToCapture(opts);

  // Seed scene
  console.log(`\nSeeding scene: ${opts.scene}`);
  await seedScene(opts.scene, opts.backendUrl, pagesToCapture);

  // Setup output directory
  const outputDir = opts.output;
  mkdirSync(outputDir, { recursive: true });
  console.log(`Output directory: ${outputDir}`);

  // Get git info
  const gitInfo = getGitInfo();

  const consoleLogs: string[] = [];
  const errors: string[] = [];
  const artifacts: Record<string, CaptureResult> = {};
  let tracePath: string | undefined;
  let browser: Awaited<ReturnType<typeof chromium.launch>> | undefined;
  let context: BrowserContext | undefined;

  try {
    // Launch browser
    console.log("\nLaunching browser...");
    // Headless Chromium has no GPU: this lets WebGL fall back to SwiftShader
    // (WebGL2 with float render targets), so the timeline's Hearth fires
    // render instead of their static glyphs. Only WebGL: forcing
    // --use-gl=angle --use-angle=swiftshader also put the compositor on
    // SwiftShader, and the first screenshot of every page then took 2.5 s on
    // an idle 4-vCPU guest and past the 30 s timeout on CI's (2026-10-07).
    const executablePath = process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH || undefined;
    browser = await chromium.launch({
      ...(executablePath ? { executablePath } : {}),
      args: ["--enable-unsafe-swiftshader"],
    });
    context = await browser.newContext({
      viewport: { width: opts.viewport.width, height: opts.viewport.height },
      isMobile: opts.viewport.isMobile,
      hasTouch: opts.viewport.hasTouch,
      deviceScaleFactor: opts.viewport.deviceScaleFactor,
      // The hearth scene captures the fires moving (flames, sparks); every
      // other scene freezes motion, which also shows the fires' still frames.
      reducedMotion: HEARTH_MOTION_SCENES.includes(opts.scene) ? "no-preference" : "reduce",
      timezoneId: "America/Los_Angeles",
      locale: "en-US",
    });

    await installSceneMocks(context, opts.scene, opts.baseUrl);

    // Start tracing if enabled
    if (opts.trace) {
      await context.tracing.start({ screenshots: true, snapshots: true });
    }

    const page = await context.newPage();

    // Capture console logs
    page.on("console", (msg) => {
      const text = `[${msg.type().toUpperCase()}] ${msg.text()}`;
      consoleLogs.push(text);
    });

    // Capture page errors
    page.on("pageerror", (err) => {
      consoleLogs.push(`[PAGE_ERROR] ${err.message}`);
    });

    // Capture request failures
    page.on("requestfailed", (request) => {
      consoleLogs.push(
        `[REQUEST_FAILED] ${request.method()} ${request.url()} - ${request.failure()?.errorText}`
      );
    });

    console.log("\nCapturing pages...");
    // A tone scene renders the same page once per tone into its own frame.
    const frames: Array<{ pageName: PageName; frameName: string; tone: SessionTone }> =
      opts.scene === "session-tones"
        ? SESSION_TONES.filter((tone) => !opts.tone || tone === opts.tone).map((tone) => ({ pageName: "session-detail" as const, frameName: `session-detail-${tone}`, tone }))
        : opts.scene === "session-background-notices" ||
            opts.scene === "session-task-streams" ||
            opts.scene === "session-claude-fidelity" ||
            opts.scene === "session-claude-narration"
          ? ["collapsed", "expanded"].map((state) => ({
              pageName: "session-detail" as const,
              frameName: `session-detail-${state}`,
              tone: "running" as const,
            }))
          : pagesToCapture.map((pageName) => ({ pageName, frameName: pageName, tone: "running" as const }));
    for (const { pageName, frameName, tone } of frames) {
      console.log(`\n${frameName}:`);
      try {
        if (opts.scene === "session-tones") {
          await installSceneMocks(context, opts.scene, opts.baseUrl, tone);
        }
        artifacts[frameName] = await captureBundle(
          context,
          page,
          pageName,
          outputDir,
          opts.baseUrl,
          opts.scene,
          frameName,
          opts.probe,
          opts.wheelMap,
          opts.cssVariant,
          opts.actions,
          opts.sweep,
        );
        const popoverFailures = artifacts[frameName].popoverFailures ?? [];
        if (popoverFailures.length > 0) {
          errors.push(`[${frameName}] ${popoverFailures.length} popover(s) off-screen, covered or clipped`);
        }
      } catch (error) {
        const { message, detail } = formatError(error);
        errors.push(`[${frameName}] ${message}`);
        consoleLogs.push(`[CAPTURE_ERROR] ${detail}`);
        artifacts[frameName] = { a11yFormat: "none", error: message };
      }
    }
  } catch (error) {
    const { message, detail } = formatError(error);
    errors.push(`[FATAL] ${message}`);
    consoleLogs.push(`[FATAL] ${detail}`);
  } finally {
    if (context && opts.trace) {
      tracePath = path.join(outputDir, "trace.zip");
      try {
        await context.tracing.stop({ path: tracePath });
        console.log(`\nTrace: ${tracePath}`);
      } catch (error) {
        const { message, detail } = formatError(error);
        errors.push(`[TRACE] ${message}`);
        consoleLogs.push(`[TRACE_ERROR] ${detail}`);
        tracePath = undefined;
      }
    }

    if (context) {
      await context.close();
    }
    if (browser) {
      await browser.close();
    }
    await stopFrontend();

    const consoleLogPath = path.join(outputDir, "console.log");
    writeFileSync(consoleLogPath, consoleLogs.join("\n"));
    console.log(`Console logs: ${consoleLogPath}`);

    const manifest = {
      timestamp: new Date().toISOString(),
      git: gitInfo,
      scene: opts.scene,
      pages: pagesToCapture,
      artifacts: {
        ...artifacts,
        trace: tracePath,
        console: consoleLogPath,
      },
      errors,
      config: {
        baseUrl: opts.baseUrl,
        backendUrl: opts.backendUrl,
        viewport_name: opts.viewportName,
        viewport: opts.viewport,
        css_variant: opts.cssVariant,
      },
    };

    const manifestPath = path.join(outputDir, "manifest.json");
    writeFileSync(manifestPath, JSON.stringify(manifest, null, 2));

    console.log(`\nManifest: ${manifestPath}`);
    if (unmockedCalls.size > 0) {
      console.warn(`\nUnmocked fixture API calls (answered 503/404, never proxied):\n  ${[...unmockedCalls].join("\n  ")}`);
    }
    if (tracePath) {
      console.log(`\nTo view trace: bunx playwright show-trace ${tracePath}`);
    }
    if (errors.length > 0) {
      console.error(`\nBundle complete with ${errors.length} error(s).`);
      process.exitCode = 1;
    } else {
      console.log("\nBundle complete!");
    }
  }
}

// Other probes import the scene mocks; only a direct run captures.
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch((e) => {
    console.error(e);
    process.exit(1);
  });
}
