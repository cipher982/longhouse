// The same journey runs on the source build before release and the installed Linux bundle after publication.
// Only synthetic files enter the Machine Agent's HOME. Nothing from the caller's provider environment is inherited.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { chromium } from "../../scripts/playwright-store-auto.mjs";
import { freePort } from "../test-runtime.js";

const [server, bin, normalizer, web] = process.argv.slice(2).map(value => resolve(value));
assert(server && bin && normalizer && web, "expected server, device bin directory, normalizer and web dist");
const fixtureId = "1dd6c481-7d7b-498a-b492-c33c917889b9";
const fixture = readFileSync(`server/tests/integration/fixtures/${fixtureId}.jsonl`, "utf8");
const port = await freePort();
const origin = `http://127.0.0.1:${port}`;
const home = mkdtempSync(join(tmpdir(), "onboarding-"));
const env = {
  HOME: home, PATH: `${bin}:/usr/bin:/bin`, LONGHOUSE_TELEMETRY: "0", LONGHOUSE_SKIP_UPDATE_NOTIFIER: "1",
  LONGHOUSE_LAUNCH_SURFACE: "test", LONGHOUSE_ENGINE_BIN: join(bin, "longhouse-engine"),
};
const secret = randomUUID();
const hostEnv = {
  ...env, LONGHOUSE_DATA_DIR: join(home, "data"), FRONTEND_DIST_DIR: web, LONGHOUSE_NORMALIZER_BIN: normalizer,
  LONGHOUSE_PASSWORD: secret, JWT_SECRET: randomUUID(), INTERNAL_API_SECRET: randomUUID(),
};
const id = randomUUID();
const hidden = randomUUID();
function history(session, project, question, root = home) {
  const cwd = join(root, project);
  const directory = join(root, ".claude/projects", cwd.replaceAll("/", "-"));
  mkdirSync(cwd, { recursive: true });
  mkdirSync(directory, { recursive: true });
  const lines = fixture.trim().split("\n").map(line => JSON.parse(line.replaceAll(fixtureId, session)));
  for (const line of lines) line.cwd = cwd;
  lines[0].message.content = question;
  writeFileSync(join(directory, session + ".jsonl"), lines.map(line => JSON.stringify(line)).join("\n") + "\n");
}
function cli(args, extra = {}) {
  return execFileSync(join(bin, "longhouse"), args, { cwd: home, env: { ...env, ...extra }, encoding: "utf8", timeout: 30000 });
}
async function stop(child) {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  const exited = once(child, "exit");
  child.kill();
  const timer = setTimeout(() => child.kill("SIGKILL"), 5000);
  try { await exited; } finally { clearTimeout(timer); }
}
// On the release runner the full installer tree is available. Exercise the
// documented command with a real terminal, a new database and no host services.
async function setupJourney(browser) {
  const root = mkdtempSync(join(tmpdir(), "first-session-"));
  let terminal;
  let screen = "";
  function launch(choose = false) {
    screen = "";
    const command = 'exec "$HOME/.local/bin/longhouse" setup --foreground' + (choose ? " --choose" : "");
    terminal = spawn("script", ["-qefc", command, "/dev/null"], {
      cwd: root, env: { HOME: root, PATH: "/usr/bin:/bin", LONGHOUSE_TELEMETRY: "0", TERM: "xterm" },
      stdio: ["pipe", "pipe", "inherit"],
    });
    terminal.stdout.setEncoding("utf8").on("data", chunk => { screen += chunk; });
  }
  async function expectPrompt(pattern) {
    for (let i = 0; i < 600; i++) {
      const match = screen.match(pattern);
      if (match) return match;
      assert.equal(terminal.exitCode, null, "setup exited before " + pattern);
      await delay(100);
    }
    // Never include the terminal buffer: it contains the private approval link.
    throw Error("setup did not reach " + pattern);
  }
  async function interrupt() {
    const exit = once(terminal, "exit", { signal: AbortSignal.timeout(15000) });
    terminal.stdin.write("\x03");
    assert.equal((await exit)[0], 0, "setup did not exit cleanly");
  }
  try {
    symlinkSync(resolve(bin, ".."), join(root, ".local"), "dir");
    const chosen = randomUUID();
    const later = randomUUID();
    const excluded = randomUUID();
    history(chosen, "garden", "Set up the greenhouse", root);
    history(excluded, "finance", "Private spending", root);
    launch();
    await expectPrompt(/Projects, all, new or quit/);
    const number = screen.split("\n").find(line => line.includes("/garden\""))?.trim().split(/\s+/)[0];
    assert.match(number ?? "", /^\d+$/, "missing garden choice");
    terminal.stdin.write(number + "\n");
    for (const prompt of [/New Longhouse password: /, /Confirm password: /]) {
      await expectPrompt(prompt);
      terminal.stdin.write(secret + "\n");
    }
    const [url] = await expectPrompt(/http:\/\/127\.0\.0\.1:\d+\/start\/[a-f0-9-]{12}/);
    assert(!screen.includes(secret), "password echoed");
    const page = await browser.newPage();
    await page.goto(url);
    await page.fill("#longhouse-password", secret);
    await page.getByRole("button", { name: "Sign in" }).click();
    await page.getByRole("button", { name: "Connect this device" }).click();
    await page.waitForURL("http://127.0.0.1:8080/timeline?setup=1");
    const row = key => page.locator(`[data-session-id="${key}"]`).first();
    await row(chosen).waitFor({ timeout: 90000 });
    history(randomUUID(), "finance", "Another private entry", root);
    history(later, "garden", "Another garden question", root);
    await row(later).waitFor({ timeout: 90000 });
    await interrupt();
    launch();
    await expectPrompt(/Keeping your sync choice/);
    await expectPrompt(/Starting sync here/);
    const token = readFileSync(join(root, ".longhouse/machine/device-token"), "utf8").trim();
    const archive = await fetch("http://127.0.0.1:8080/api/agents/sessions/archive-manifest?days_back=3650&limit=200", {
      signal: AbortSignal.timeout(10000), headers: { "X-Agents-Token": token },
    });
    assert(archive.ok);
    assert.deepEqual((await archive.json()).sessions.map(item => item.id).sort(), [chosen, later].sort());
    await interrupt();
    // Account opt-ins are independent of the per-project selection.
    const account = join(root, ".claude-personal");
    mkdirSync(join(account, "projects"), { recursive: true });
    writeFileSync(join(account, "settings.json"), "{}");
    execFileSync(join(bin, "longhouse"), ["machine", "scope", "--account", account], {
      cwd: root, env: { HOME: root, PATH: "/usr/bin:/bin", LONGHOUSE_TELEMETRY: "0" }, timeout: 30000,
    });
    const scope = () => JSON.parse(readFileSync(join(root, ".longhouse/machine/import-scope.json"), "utf8"));
    const before = scope().accounts;
    assert.equal(before.length, 1);
    launch(true);
    await expectPrompt(/Projects, all, new or quit/);
    terminal.stdin.write("new\n");
    await expectPrompt(/Starting sync here/);
    assert.deepEqual(scope().accounts, before);
    assert(scope().since && !scope().selected);
    await interrupt();
    await page.close();
    console.log("Local setup, browser approval, continuous sync, exclusions, Ctrl-C, reopen and account retention passed");
  } finally {
    await stop(terminal);
    rmSync(root, { recursive: true, force: true });
  }
}

let host, agent, browser;
async function start() {
  host = spawn(server, ["serve", "--host", "127.0.0.1", "--port", String(port)], {
    cwd: home, env: hostEnv, stdio: ["ignore", "ignore", "inherit"],
  });
  for (let i = 0; i < 120; i++) {
    assert.equal(host.exitCode, null, "server exited");
    if (await fetch(origin + "/api/readyz", { signal: AbortSignal.timeout(1000) }).then(r => r.ok, () => false)) return;
    await delay(250);
  }
  throw Error("server failed to become ready");
}
try {
  history(id, "garden", "Repair the marigold irrigation schedule");
  history(hidden, "finance", "Keep this private ledger local");
  await start();
  browser = await chromium.launch({ executablePath: process.env.ONBOARDING_CHROMIUM });
  if (process.env.ONBOARDING_SETUP === "1") await setupJourney(browser);
  const page = await browser.newPage();
  await page.goto(origin);
  await page.fill("#longhouse-password", secret);
  await page.getByRole("button", { name: "Sign in" }).click();
  await page.getByText("Create a server command").click();
  await page.getByTestId("devices-create-token").click();
  await page.fill("#device-name", "garden");
  await page.getByRole("button", { name: "Create command" }).click();
  const command = await page.getByTestId("connect-server-command").locator("code").innerText();
  const token = command.match(/LONGHOUSE_DEVICE_TOKEN='(zdt_[^']+)'/)?.[1];
  assert(token && command.includes(`LONGHOUSE_URL='${origin}'`), "invalid server command");
  cli(["auth", "--url", origin, "--device", "garden"], { LONGHOUSE_DEVICE_TOKEN: token });
  agent = spawn(env.LONGHOUSE_ENGINE_BIN, ["connect"], { cwd: home, env, stdio: ["ignore", "ignore", "inherit"] });
  await page.goto(origin + "/timeline");
  await page.getByText("longhouse machine scope", { exact: true }).waitFor();
  assert.match(cli(["machine", "scope"]), /0 in scope, 2 not imported/);
  if (process.env.ONBOARDING_SHOT) await page.screenshot({ path: process.env.ONBOARDING_SHOT });
  cli(["machine", "scope", "--project", join(home, "garden")]);
  const row = page.locator(`[data-session-id="${id}"]`).first();
  await row.waitFor({ timeout: 90000 });
  console.log("Selected session appeared without a reload");
  await stop(host);
  await start();
  await page.reload();
  await page.getByText("1 of 1 machine online", { exact: true }).first().waitFor();
  await row.waitFor();
  const search = page.locator('input[type="search"]').first();
  await search.fill("marigold");
  await search.press("Enter");
  await page.getByText("1 result", { exact: true }).first().waitFor();
  await row.click();
  await page.getByText(/I don't have any MCP tools/).first().waitFor();
  const response = await fetch(origin + "/api/agents/sessions/archive-manifest?days_back=3650&limit=200", {
    signal: AbortSignal.timeout(10000),
    headers: { "X-Agents-Token": token },
  });
  assert(response.ok);
  assert.deepEqual((await response.json()).sessions.map(item => item.id), [id]);
  console.log("Restart, search, transcript and exclusion checks passed");
} finally {
  const stopped = await Promise.allSettled([browser?.close(), stop(agent), stop(host)]);
  rmSync(home, { recursive: true, force: true });
  for (const result of stopped) if (result.status === "rejected") throw result.reason;
}
