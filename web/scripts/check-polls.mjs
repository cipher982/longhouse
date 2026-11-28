#!/usr/bin/env node
// Every timer that can poll in web/src is listed in web/poll-allowlist.json with
// a reason. Live state reaches the browser by push (SSE); a poll is a fallback,
// a support-tier page or a clock tick, and has to say which. A new
// `refetchInterval` or `setInterval(` (or a changed count in a listed file)
// fails until someone adds or updates its entry.
import { readFileSync, readdirSync } from "node:fs";
import path from "node:path";

const webRoot = path.resolve(import.meta.dirname, "..");
const src = path.join(webRoot, "src");
const allowlistPath = path.join(webRoot, "poll-allowlist.json");
const PATTERNS = { refetchInterval: /\brefetchInterval\b/g, setInterval: /\bsetInterval\s*\(/g };
const SKIP = /(\.test\.|\.spec\.|\.stories\.|\/__tests__\/|\/test\/)/;

function walk(dir, out) {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      if (entry.name === "generated" || entry.name === "node_modules") continue;
      walk(full, out);
    } else if (/\.(ts|tsx)$/.test(entry.name) && !SKIP.test(full)) {
      out.push(full);
    }
  }
  return out;
}

const found = new Map();
for (const file of walk(src, [])) {
  const text = readFileSync(file, "utf8");
  const counts = {};
  let any = false;
  for (const [kind, re] of Object.entries(PATTERNS)) {
    counts[kind] = (text.match(re) ?? []).length;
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
      "(stream fallback, support-tier page, clock tick, ...).",
  );
  process.exit(1);
}
console.log(`web polls: OK (${found.size} files, all listed)`);
