import { expect } from "@playwright/test";
import { signalProcessGroup } from "../test-runtime.js";
import { execFile, execFileSync, spawn } from "child_process";
import fs from "fs";
import http from "http";
import type { AddressInfo } from "net";
import os from "os";
import path from "path";
import { fileURLToPath } from "url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, "../..");

let cachedEngineBin: string | null = null;

function resolveCargoProfile(): string {
  const configured = process.env.CARGO_PROFILE?.trim();
  if (configured) return configured;
  return fs.existsSync("/work/.build/cargo-target/ci-test")
    ? "ci-test"
    : "debug";
}

function resolveArtifactPath(profile: string): string {
  return execFileSync(
    "python3",
    [
      path.join(REPO_ROOT, "scripts/build/cargo.py"),
      "artifact",
      "--profile",
      profile,
      "--bin",
      "longhouse-engine",
    ],
    { cwd: REPO_ROOT, encoding: "utf8" },
  ).trim();
}

export function ensureEngineBinary(): string {
  if (cachedEngineBin && fs.existsSync(cachedEngineBin)) {
    return cachedEngineBin;
  }
  const explicit = process.env.LONGHOUSE_ENGINE_BIN?.trim();
  if (explicit) {
    if (!fs.existsSync(explicit)) {
      throw new Error(`LONGHOUSE_ENGINE_BIN does not exist: ${explicit}`);
    }
    cachedEngineBin = explicit;
    return explicit;
  }

  const profile = resolveCargoProfile();
  const binaryPath = resolveArtifactPath(profile);
  // Always run an incremental Cargo build once per Playwright worker when
  // LONGHOUSE_ENGINE_BIN is unset so local Rust engine edits are picked up.
  execFileSync(
    "python3",
    [path.join(REPO_ROOT, "scripts/build/generate_build_identity.py")],
    { cwd: REPO_ROOT, stdio: "inherit" },
  );
  execFileSync(
    "python3",
    [
      path.join(REPO_ROOT, "scripts/build/cargo.py"),
      "exec",
      "--",
      "build",
      "--manifest-path",
      "engine/Cargo.toml",
      "--profile",
      profile,
      "--bin",
      "longhouse-engine",
      "--bin",
      "longhouse-normalizer",
    ],
    { cwd: REPO_ROOT, stdio: "inherit" },
  );
  if (!fs.existsSync(binaryPath)) {
    throw new Error(`Expected built longhouse-engine at ${binaryPath}`);
  }
  cachedEngineBin = binaryPath;
  return binaryPath;
}

export async function shipTranscriptFile(options: {
  engineBin: string;
  filePath: string;
  backendUrl: string;
  token: string;
  provider: "claude" | "codex";
  machineName: string;
  engineDbPath: string;
}): Promise<Record<string, unknown>> {
  const stdout = await new Promise<string>((resolve, reject) => {
    execFile(
      options.engineBin,
      [
        "ship",
        "--file",
        options.filePath,
        "--url",
        options.backendUrl,
        "--token",
        options.token,
        "--provider",
        options.provider,
        "--db",
        options.engineDbPath,
        "--machine-name",
        options.machineName,
        "--json",
      ],
      {
        cwd: REPO_ROOT,
        encoding: "utf8",
        timeout: 30_000,
      },
      (err, out, stderr) => {
        if (err) {
          reject(
            new Error(
              `longhouse-engine ship failed: ${err.message}\nstdout: ${out}\nstderr: ${stderr}`,
            ),
          );
          return;
        }
        resolve(out);
      },
    );
  });
  const jsonStart = stdout.indexOf("{");
  if (jsonStart < 0) {
    throw new Error(`longhouse-engine ship emitted no JSON summary: ${stdout}`);
  }
  const summary = JSON.parse(stdout.slice(jsonStart)) as Record<string, unknown>;
  if (summary.status !== "ok") {
    throw new Error(`longhouse-engine ship failed: ${JSON.stringify(summary)}`);
  }
  return summary;
}

export function makeTempEngineDir(prefix: string): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix));
}

/**
 * Forward requests from the standalone Rust CLI through a loopback proxy that
 * tags each request with X-Test-Worker so ingested rows land in this worker's DB.
 */
export async function withWorkerHeaderProxy<T>(
  backendUrl: string,
  workerId: string,
  fn: (proxyUrl: string) => Promise<T> | T,
  prior?: { generation: string; witnessedEmpty: boolean },
): Promise<T> {
  const upstream = new URL(backendUrl);
  const server = http.createServer((req, res) => {
    const headers: http.OutgoingHttpHeaders = {
      ...req.headers,
      "x-test-worker": workerId,
      host: upstream.host,
    };
    const fail = (error: unknown) => {
      if (res.writableEnded) return;
      if (!res.headersSent) res.writeHead(502, { "content-type": "text/plain" });
      res.end(String(error));
    };
    const priorEnvelope = prior && req.url?.includes("/storage/v2/envelopes");
    if (priorEnvelope) delete headers["content-length"];
    const proxyReq = http.request(
      {
        hostname: upstream.hostname,
        port: upstream.port,
        path: req.url,
        method: req.method,
        headers,
      },
      (proxyRes) => {
        if (prior && req.url?.includes("/storage/v2/capabilities")) {
          // Negotiate plain JSON for the pre-upgrade engine fixture.
          let body = "";
          proxyRes.on("data", (chunk) => { body += chunk; });
          proxyRes.on("end", () => {
            try {
              const capabilities = JSON.parse(body);
              res.writeHead(proxyRes.statusCode ?? 502, { "content-type": "application/json" });
              res.end(JSON.stringify({ ...capabilities, envelope_content_encodings: ["identity"] }));
            } catch (error) {
              fail(error);
            }
          });
          return;
        }
        res.writeHead(proxyRes.statusCode ?? 502, proxyRes.headers);
        proxyRes.pipe(res);
      },
    );
    proxyReq.on("error", fail);
    if (priorEnvelope) {
      // Only change the generation identity. The captured bytes, witness,
      // and rendered rows must all come from the real engine.
      let body = "";
      req.setEncoding("utf8");
      req.on("data", (chunk) => { body += chunk; });
      req.on("end", () => {
        try {
          const envelope = JSON.parse(body);
          prior.witnessedEmpty ||= envelope.render.records.length === 0 &&
            envelope.facts.some((fact: { kind: string }) => fact.kind === "capture.witness");
          envelope.render.generation_id = prior.generation;
          envelope.render.parser_revision = "engine-parser-v18";
          proxyReq.end(JSON.stringify(envelope));
        } catch (error) {
          fail(error);
          proxyReq.destroy();
        }
      });
    } else {
      req.pipe(proxyReq);
    }
  });

  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => resolve());
  });
  try {
    const addr = server.address() as AddressInfo;
    return await fn(`http://127.0.0.1:${addr.port}`);
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
}

// Restart only this fixture's host, retaining its database and raw object store.
// Reuse the suite's production web build and the regular backend process owner.
export async function withUpgradeHost(
  root: string,
  port: number,
  phase: "prior" | "paused" | "rebuilt" | "reopened",
  run: (url: string) => Promise<void>,
): Promise<void> {
  const normalizer = process.env.LONGHOUSE_NORMALIZER_BIN ||
    path.join(path.dirname(ensureEngineBinary()), "longhouse-normalizer");
  fs.accessSync(normalizer, fs.constants.X_OK);
  const child = spawn(process.execPath, [path.join(REPO_ROOT, "e2e/spawn-test-backend.js"), "--worker-owned"], {
    env: {
      ...process.env,
      E2E_DB_DIR: path.join(root, "db"),
      E2E_BACKEND_PORT: String(port),
      FRONTEND_DIST_DIR: path.join(process.env.LONGHOUSE_TEST_ROOT!, "web-dist"),
      // An available normalizer replaces Claude's wire render inline, even
      // if the host has not advertised the capability to the machine.
      LONGHOUSE_NORMALIZER_BIN: phase === "prior" ? "/dev/null" : normalizer,
      LONGHOUSE_HOST_RENDER: phase === "prior" ? "0" : "1",
      LONGHOUSE_RENDER_SHADOW: phase === "prior" ? "0" : "1",
      LONGHOUSE_RENDER_SHADOW_BOOT_QUIET_SECONDS: phase === "paused" ? "3600" : "0",
    },
    stdio: ["ignore", "inherit", "inherit", "ipc"],
  });
  let backendPid: number | undefined;
  child.once("message", (pid) => {
    if (typeof pid === "number") backendPid = pid;
  });
  const url = `http://127.0.0.1:${port}`;
  try {
    await expect.poll(async () => {
      if (child.exitCode !== null) throw new Error(`Upgrade backend exited with ${child.exitCode}`);
      return fetch(`${url}/api/health/db`).then((r) => r.ok, () => false);
    }, { timeout: 15_000 }).toBe(true);
    await run(url);
  } finally {
    child.kill("SIGTERM");
    try {
      // The regular wrapper escalates after 5s. Bound the wait even if it hangs.
      await expect.poll(() => child.exitCode ?? child.signalCode, { timeout: 7_000 }).not.toBeNull();
    } catch (error) {
      if (backendPid) signalProcessGroup(backendPid, "SIGKILL");
      child.kill("SIGKILL");
      throw error;
    }
  }
}
