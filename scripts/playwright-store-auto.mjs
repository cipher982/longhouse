// Chromium for this process, from Longhouse's private browser store (see
// playwright-store.mjs for why), installed once only if it is missing.
//
//   import { chromium } from "../playwright-store-auto.mjs";
//   import type { Page } from "playwright";
//
// Never take `chromium` from "playwright" directly: under Bun that import loads
// Playwright before this module runs, and it looks in ~/.cache/ms-playwright
// instead of the store (see loadPlaywright). Playwright configs, which the CLI
// loads after Playwright, use a bare `import "../scripts/playwright-store-auto.mjs"`
// so their workers inherit the store path. scripts/tests/playwright-store.test.mjs
// fails the build on a script that skips this module or imports Playwright directly.
import { ensureBrowsersSync, loadPlaywright } from "./playwright-store.mjs";

ensureBrowsersSync(["chromium"]);

export const { chromium } = loadPlaywright();
