import "../scripts/playwright-store-auto.mjs";
import fs from "fs";
import path from "path";
import { devices } from "@playwright/test";
import { ensureTestRuntime, stripAmbientSecrets } from "./test-runtime.js";

const VISUAL_BASELINE_PATH = "{testDir}/{testFilePath}-snapshots/{arg}-chromium-linux{ext}";
stripAmbientSecrets();
const runtime = ensureTestRuntime();
const artifactDir = path.join(runtime.artifactDir, "playwright");
const outputDir = path.join(artifactDir, "test-results");
fs.mkdirSync(outputDir, { recursive: true });

process.env.NODE_ENV = "test";
process.env.TESTING = "1";

const reporters = process.env.VERBOSE
  ? [
      ["list"],
      ["html", { open: "never", outputFolder: path.join(artifactDir, "html") }],
      ["junit", { outputFile: path.join(artifactDir, "junit.xml") }],
    ]
  : [
      // Every host and record here is a fixture, so failure text may reach a public CI log. CI discards
      // errors.txt, and without this a failure there leaves only a test name.
      ["./reporters/minimal-reporter.ts", { outputDir: artifactDir, printErrors: true }],
      ["html", { open: "never", outputFolder: path.join(artifactDir, "html") }],
      ["junit", { outputFile: path.join(artifactDir, "junit.xml") }],
    ];

// These need a compiled longhouse-engine, so `make test-e2e-engine` runs them beside the other lanes that do.
const SPECS_WITH_A_REAL_ENGINE = ["**/signal-fidelity.spec.ts"];

const config = {
  testDir: "./tests",
  outputDir,

  use: {
    headless: true,
    viewport: { width: 1280, height: 800 },
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
    // Recording every test and discarding the video on pass cost ~16% of the
    // suite. Failures keep the trace (screenshots, DOM, network) instead.
    video: "off",
    navigationTimeout: 30_000,
    actionTimeout: 10_000,
  },

  // Visual baselines are Linux renders made on the ci VM (see the
  // qa-ui-baseline targets). Both screenshot APIs share one honest name; only
  // the single-worker visual-baseline project writes them.
  snapshotPathTemplate: VISUAL_BASELINE_PATH,
  expect: {
    toHaveScreenshot: {
      pathTemplate: VISUAL_BASELINE_PATH,
    },
  },

  globalSetup: "./test-setup.js",
  fullyParallel: true,
  // Each worker has a Runtime Host of its own (tests/fixtures.ts).
  workers: Number(process.env.PLAYWRIGHT_WORKERS) || 4,
  retries: process.env.CI ? 2 : 1,
  reporter: reporters,

  projects: [
    {
      name: "core",
      testDir: "./tests/core",
      testIgnore: SPECS_WITH_A_REAL_ENGINE,
      retries: 0,
      timeout: 60_000,
      use: { ...devices["Desktop Chrome"] },
    },
    {
      name: "engine",
      testDir: "./tests/core",
      testMatch: SPECS_WITH_A_REAL_ENGINE,
      retries: 0,
      timeout: 60_000,
      use: { ...devices["Desktop Chrome"] },
    },
    {
      name: "chromium",
      testDir: "./tests",
      testIgnore: ["**/core/**", "**/*.test.ts", "**/ui_baseline_*.spec.ts"],
      use: { ...devices["Desktop Chrome"] },
    },
    {
      name: "visual-baseline",
      testDir: "./tests",
      testMatch: ["**/ui_baseline_*.spec.ts"],
      workers: 1,
      use: { ...devices["Desktop Chrome"] },
    },
  ],
};

export default config;
