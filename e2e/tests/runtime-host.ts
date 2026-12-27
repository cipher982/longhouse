import { expect } from "@playwright/test";
import { spawn } from "child_process";
import path from "path";
import { fileURLToPath } from "url";
import { freePort, signalProcessGroup } from "../test-runtime.js";

const SPAWN_SCRIPT = fileURLToPath(new URL("../spawn-test-backend.js", import.meta.url));

export type RuntimeHost = { url: string; stop: () => Promise<void> };

/**
 * One Runtime Host with its own database and object store under `root`, serving the production web build
 * test-setup.js made: one origin for pages, API and streams, as a user's host is.
 */
export async function startRuntimeHost(
  root: string,
  { port, env = {} }: { port?: number; env?: Record<string, string> } = {},
): Promise<RuntimeHost> {
  port ??= await freePort();
  const child = spawn(process.execPath, [SPAWN_SCRIPT], {
    env: {
      ...process.env,
      E2E_DB_DIR: path.join(root, "db"),
      E2E_BACKEND_PORT: String(port),
      FRONTEND_DIST_DIR: path.join(process.env.LONGHOUSE_TEST_ROOT!, "web-dist"),
      ...env,
    },
    stdio: ["ignore", "inherit", "inherit", "ipc"],
  });
  let backendPid: number | undefined;
  child.once("message", (pid) => {
    if (typeof pid === "number") backendPid = pid;
  });
  const url = `http://127.0.0.1:${port}`;
  const stop = async () => {
    child.kill("SIGTERM");
    try {
      // The wrapper escalates after 5s. Bound the wait even if it hangs.
      await expect
        .poll(() => child.exitCode ?? child.signalCode, { timeout: 7_000, intervals: [20, 50, 100] })
        .not.toBeNull();
    } catch (error) {
      if (backendPid) signalProcessGroup(backendPid, "SIGKILL");
      child.kill("SIGKILL");
      throw error;
    }
  };
  try {
    await expect
      .poll(
        async () => {
          if (child.exitCode !== null) throw new Error(`Runtime Host exited with ${child.exitCode}`);
          return fetch(`${url}/api/health/db`).then((r) => r.ok, () => false);
        },
        { timeout: 30_000, intervals: [50, 100, 250] },
      )
      .toBe(true);
  } catch (error) {
    await stop();
    throw error;
  }
  return { url, stop };
}
