#!/usr/bin/env bun
/**
 * Session replay: does a live session page stay calm and truthful through a
 * whole turn? Plays tapes (session-replay/) against the real SessionDetailPage
 * in headless Chromium, samples every animation frame, and judges the frames:
 * nothing disappears before its replacement is drawn, seen text stays (once),
 * the reader's place holds, the dock keeps its height, work in progress is
 * always named, and work does not pile up between messages.
 *
 *   bun scripts/qa/session-replay.ts [--only=a,b] [--faults=none,late_rows|all]
 *       [--every-tape] [--tape=file.json] [--strips] [--report] [--out=dir]
 *       [--shard=i/n]
 *
 * A fault listed in FAULT_TAPES (session-replay/faults.ts) plays only on the
 * generated tapes it names; --every-tape plays it on all of them.
 *
 * --tape plays a recording made by capture-live-status.ts. Recordings are
 * private session history: they live outside the repository.
 * --shard plays every nth run starting at the ith (0-based), so n machines
 * together play each run once. CI uses it: more browsers on one machine starve
 * the frame capture.
 * --strips also saves PNGs through the turn. --report judges but exits 0.
 * Output: results.json, frames-<run>.json, story-<run>.txt and PNGs under --out.
 */
import { chromium } from "../playwright-store-auto.mjs";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import type { Browser } from "playwright";
import { ensureFrontend, selectScenarios } from "../ui/frontend";
import { FAULT_TAPES, FAULTS } from "./session-replay/faults";
import { dump, judge, type Check } from "./session-replay/judge";
import { Player } from "./session-replay/player";
import { stateTapes } from "./session-replay/states";
import { tapeFromFile, type Tape } from "./session-replay/tape";

const arg = (name: string) => process.argv.find((a) => a.startsWith(`--${name}=`))?.slice(name.length + 3);
const only = arg("only")?.split(",").filter(Boolean);
const faultArg = arg("faults") ?? "none";
const faults = faultArg === "all" ? Object.keys(FAULTS) : faultArg.split(",");
const outDir = arg("out") ?? path.join("/tmp/agents/session-replay", new Date().toISOString().replace(/[-:]/g, "").slice(0, 15));
mkdirSync(outDir, { recursive: true });
const BASE_URL = process.env.FRONTEND_URL ?? `http://127.0.0.1:${process.env.WEB_STABILITY_PORT ?? 47298}`;

const file = arg("tape");
const everyTape = Boolean(file) || process.argv.includes("--every-tape");
const plays = (fault: string, tape: Tape) => everyTape || !FAULT_TAPES[fault] || FAULT_TAPES[fault]!.includes(tape.name);
let tapes: Tape[];
if (file) {
  tapes = [tapeFromFile(path.basename(file, ".json"), JSON.parse(readFileSync(file, "utf8")), Number(arg("limit") ?? 80))];
} else {
  const all = stateTapes();
  // A renamed tape must not silently drop out of a fault's scope.
  const unknown = Object.values(FAULT_TAPES).flat().filter((name) => !all.some((t) => t.name === name));
  if (unknown.length) throw new Error(`FAULT_TAPES names tapes that do not exist: ${unknown.join(", ")}`);
  tapes = selectScenarios(all, only);
}

const allRuns = tapes.flatMap((tape) => faults.filter((fault) => plays(fault, tape)).map((fault) => ({ run: `${tape.name}.${fault}`, tape: FAULTS[fault](structuredClone(tape)) })));
const [shard, shards] = (arg("shard") || "0/1").split("/").map(Number);
if (!Number.isInteger(shard) || !Number.isInteger(shards) || shard < 0 || shard >= shards) throw new Error(`--shard must be i/n with 0 <= i < n, got ${arg("shard")}`);
const runs = allRuns.filter((_, index) => index % shards === shard);
if (!runs.length) throw new Error("No replay runs match the selected tapes, faults and shard");
const expectedRuns = runs.length;
const results: Array<{ run: string; checks: Check[]; error?: string }> = [];
const stop = await ensureFrontend(BASE_URL, { handleSignals: false, bundled: true });
let browser: Browser | null = null;
try {
  browser = await chromium.launch({ args: ["--enable-unsafe-swiftshader"], executablePath: process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE || undefined });
  const chrome = browser;
  const next = async (): Promise<void> => {
    const job = runs.shift();
    if (!job) return;
    const player = new Player(job.tape, job.tape.viewport, { fast: process.argv.includes("--fast") });
    try {
      await player.open(chrome, BASE_URL);
      const played = await player.play(async (label) => {
        // A screenshot stalls the driver, so mid-turn ones are opt-in.
        if (label !== "end" && !process.argv.includes("--strips")) return;
        await player.page.screenshot({ path: path.join(outDir, `${job.run}-${label}.png`) }); });
      writeFileSync(path.join(outDir, `frames-${job.run}.json`), JSON.stringify(played));
      writeFileSync(path.join(outDir, `story-${job.run}.txt`), dump(played.frames));
      results.push({ run: job.run, checks: judge(job.tape, played) });
    } catch (error) {
      results.push({ run: job.run, checks: [], error: String((error as Error).stack ?? error) });
    } finally {
      await player.close();
    }
    return next();
  };
  await Promise.all(Array.from({ length: Number(arg("jobs") ?? 3) }, next));
} finally {
  await browser?.close();
  await stop();
}

if (results.length !== expectedRuns) throw new Error(`Ran ${results.length} of ${expectedRuns} selected replays`);
results.sort((a, b) => a.run.localeCompare(b.run));
let failed = 0;
for (const r of results) {
  console.log(`\n== ${r.run}`);
  if (r.error) { failed += 1; console.log(`   ERROR ${r.error.split("\n").slice(0, 3).join("\n   ")}`); continue; }
  for (const c of r.checks) {
    if (!c.pass) failed += 1;
    console.log(`   ${c.pass ? "ok  " : "FAIL"} ${c.name.padEnd(28)} ${String(c.value).padStart(7)} ${c.unit} (<= ${c.budget})${c.evidence ? `  ${c.evidence}` : ""}`);
  }
}
writeFileSync(path.join(outDir, "results.json"), JSON.stringify({ results, failed }, null, 2));
console.log(`\n${failed} failed checks over ${results.length} of ${allRuns.length} runs. ${path.join(outDir, "results.json")}`);
process.exit(failed > 0 && !process.argv.includes("--report") ? 1 : 0);
