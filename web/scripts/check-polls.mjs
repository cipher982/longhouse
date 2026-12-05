#!/usr/bin/env node
// Every timer that can poll, and every endless animation, in web/src is listed
// in web/poll-allowlist.json with a reason. Live state reaches the browser by
// push (SSE); a poll is a fallback, a support-tier page or a clock tick, and has
// to say which. An endless animation (`animation: ... infinite`, or
// `iterations: Infinity`) keeps Chrome drawing every vsync and holds a ProMotion
// panel at full refresh for as long as it runs; a working indicator should
// blink on the shared heartbeat (src/shared/hooks/useHeartbeat.ts) instead. A
// new one (or a changed count in a listed file) fails until someone adds or
// updates its entry.
import { readFileSync, readdirSync } from "node:fs";
import path from "node:path";

const webRoot = path.resolve(import.meta.dirname, "..");
const src = path.join(webRoot, "src");
const allowlistPath = path.join(webRoot, "poll-allowlist.json");
const PATTERNS = {
  refetchInterval: { re: /\brefetchInterval\b/g, files: /\.(ts|tsx)$/ },
  setInterval: { re: /\bsetInterval\s*\(/g, files: /\.(ts|tsx)$/ },
  infiniteAnimation: {
    re: /\banimation(?:-iteration-count)?\s*:[^;{}]*\binfinite\b|\banimationIterationCount\s*:\s*["'`]infinite|\biterations\s*:\s*(?:Number\.POSITIVE_INFINITY|Infinity)\b/g,
    files: /\.(ts|tsx|css)$/,
  },
};
const SKIP = /(\.test\.|\.spec\.|\.stories\.|\/__tests__\/|\/test\/)/;

function walk(dir, out) {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      if (entry.name === "generated" || entry.name === "node_modules") continue;
      walk(full, out);
    } else if (/\.(ts|tsx|css)$/.test(entry.name) && !SKIP.test(full)) {
      out.push(full);
    }
  }
  return out;
}

const found = new Map();
for (const file of walk(src, [])) {
  let text = readFileSync(file, "utf8");
  if (file.endsWith(".css")) text = text.replace(/\/\*[\s\S]*?\*\//g, "");
  const counts = {};
  let any = false;
  for (const [kind, { re, files }] of Object.entries(PATTERNS)) {
    counts[kind] = files.test(file) ? (text.match(re) ?? []).length : 0;
    any ||= counts[kind] > 0;
  }
  if (any) found.set(path.relative(webRoot, file), counts);
}

const allowlist = JSON.parse(readFileSync(allowlistPath, "utf8"));
const listed = new Map(allowlist.polls.map((entry) => [entry.file, entry]));
const problems = [];

for (const [file, counts] of found) {
  const entry = listed.get(file);
  if (!entry) {
    problems.push(`${file}: not in poll-allowlist.json (${JSON.stringify(counts)})`);
    continue;
  }
  if (!entry.reason || entry.reason.trim().length < 10) problems.push(`${file}: entry needs a real reason`);
  for (const kind of Object.keys(PATTERNS)) {
    const expected = entry[kind] ?? 0;
    if (counts[kind] !== expected) {
      problems.push(`${file}: ${kind} appears ${counts[kind]}x, allowlist says ${expected}`);
    }
  }
}
for (const file of listed.keys()) {
  if (!found.has(file)) problems.push(`${file}: listed but has no polls any more; remove the entry`);
}

if (problems.length) {
  console.error("web polls: allowlist out of date (web/poll-allowlist.json):");
  for (const p of problems) console.error(`  ${p}`);
  console.error(
    "Live state should arrive by push. If this poll is really needed, add or update its entry with the reason " +
      "(stream fallback, support-tier page, clock tick, ...). An endless animation on an app surface should " +
      "blink on the shared heartbeat (src/shared/hooks/useHeartbeat.ts) instead.",
  );
  process.exit(1);
}
console.log(`web polls and endless animations: OK (${found.size} files, all listed)`);
