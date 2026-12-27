/**
 * Global Playwright setup: the production web build every worker's Runtime Host
 * serves (tests/runtime-host.ts). It lives in the run root, never web/dist.
 */

import { execFileSync } from "child_process";
import path from "path";
import { fileURLToPath } from "url";
import { ensureTestRuntime, safeChildEnvironment } from "./test-runtime.js";

export default async function globalSetup() {
  const runtime = ensureTestRuntime();
  console.log(`E2E setup: isolated run root ${runtime.root}`);
  execFileSync(
    "bunx",
    ["vite", "build", "--logLevel", "warn", "--outDir", path.join(runtime.root, "web-dist"), "--emptyOutDir"],
    {
      cwd: fileURLToPath(new URL("../web", import.meta.url)),
      env: safeChildEnvironment({ VITE_AUTH_ENABLED: "false" }),
      stdio: "inherit",
    },
  );
}
