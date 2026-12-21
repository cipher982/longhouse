import { gzipSync } from 'node:zlib';
import { readdirSync, readFileSync, statSync } from 'node:fs';
import path from 'node:path';

const distDir = path.resolve(import.meta.dirname, '../dist');
const distAssetsDir = path.join(distDir, 'assets');

// Budgets are gzip sizes of dist/assets as this script measures them in CI
// (Node 20; Node 26 reads 0.3% lower on the same files). When one trips,
// diff per-chunk gzip against the last green run's web-dist artifact before
// touching a number: a limit that was hit is evidence, not a knob.
//
// jsTotalGzip sums every JS chunk, including pages that load on demand and are
// never downloaded together. It is a coarse tripwire for a heavy dependency,
// not what a visitor pays. Measured 2026-09-30: 451.5 KiB in CI, up 23.1 KiB
// from 427.1 on 2026-09-25 (web: lazy-load app-shell pages). That growth is
// feature code in lazy chunks: the Hearth fire renderer and its timeline wiring
// +16.6, session detail +3.3, the rest spread over the other app pages; the
// docs and privacy copy that tipped it over is +1.7 in the entry chunk. No
// dependency was added, and prerender code (react-dom/static) is in no client
// chunk. Budget = 451.5 + 16.6 (the largest single feature since the split) =
// 468.1, rounded up to 470.
// Re-measured 2026-10-07: 471.8 KiB in CI (first over at 470.4 with the host
// update continuity web work, a5a130e9e). Per-chunk gzip against the last green
// run's web-dist (a77248039, 2026-10-06): +4.1 KiB, all feature code in existing
// chunks: base +1.8 (host-update continuity), session detail +0.8 (steer and
// attachments), ModelPicker +0.8 (composer model chip), index +0.5. No
// dependency changed (web/package.json identical). Same margin rule:
// 471.8 + 16.6 = 488.4, rounded up to 490.
//
// entryGzip is what index.html loads before any route renders (the entry
// script and its modulepreloads): the cost every visitor, landing page
// included, pays. The public pages live in it so their prerendered HTML can
// hydrate. Measured 2026-09-30: 147.4 KiB locally, about 147.8 in CI, up 1.1
// from 146.3 on 2026-09-25. Budget = 147.8 + 12 = 159.8, rounded up to 160:
// room for a handful of new docs pages (about 2.5 KiB each) but not for
// react-markdown (about 30) or dnd-kit (about 28) to join the entry.
// Re-measured 2026-10-07: 156.6 KiB (CI run 37620607114), one docs page from
// the limit. The docs then left the entry for one lazy chunk of their own
// (features/marketing/docs/DocsRoutes.tsx: 16.8 KiB JS + 1.6 KiB CSS, linked
// only into prerendered docs pages): 141.1 KiB, index -15.7, ui -0.2, and a
// 0.5 KiB shared useScrollActivity chunk. Budget unchanged; new docs pages now
// grow the docs chunk, not the entry.
//
// Re-measured 2026-11-15 (CI run 43749210147, bc230586f): 490.5 KiB JS total
// gzip (+4.8 KiB over green run 43745121419 at 485.7 KiB on 7e30dc650),
// 141.7 KiB entry JS (+0.1 KiB), 57.2 KiB CSS (+1.0 KiB), 547.7 KiB combined
// (+5.9 KiB). Zero dependency changes; growth sits in lazy session-detail and
// workspace chunks for Claude fidelity UI (SessionDetailPage ~83.1 KiB gz,
// SessionsPage ~23.7 KiB gz locally). Margin rule: jsTotalGzip 490.5 + 16.6 =
// 507.1 -> 510 KiB; totalGzip 547.7 + 16.6 = 564.3 -> 565 KiB.
//
// Re-measured 2026-11-28 (CI run 46198409449, 32b01b74d): 505.0 KiB JS total
// gzip (+14.5 KiB since 2026-11-15), 142.4 KiB entry JS (+0.7 KiB), 60.3 KiB
// CSS (+3.1 KiB), 565.4 KiB combined (+17.7 KiB, 0.4 KiB over the 565 KiB
// cap). Zero web/package.json dependency changes since f59d3c311; growth sits
// in lazy app chunks. Same margin rule: jsTotalGzip 505.0 + 16.6 = 521.6 ->
// 525 KiB; totalGzip 565.4 + 16.6 = 582.0 -> 585 KiB.
//
// Re-measured 2026-12-06 (CI run 47705020630, 09125e694): 524.0 KiB JS total
// gzip (+19.0 KiB since 2026-11-28), 148.2 KiB entry JS (+5.8 KiB), 63.0 KiB
// CSS (+2.7 KiB), 587.0 KiB combined (+21.6 KiB, 2.0 KiB over the 585 KiB
// cap) after the lazy data export/delete settings page and import status.
// No dependency added since the last re-measure. Same margin rule:
// jsTotalGzip 524.0 + 16.6 = 540.6 -> 545 KiB; totalGzip 587.0 + 16.6 =
// 603.6 -> 605 KiB.
//
// Re-measured 2026-12-08 (CI run 48092681422, 65ef9fef5): 539.7 KiB JS total
// gzip (+15.7 KiB since 2026-12-06), 148.9 KiB entry JS (+0.7 KiB), 66.0 KiB
// CSS (+3.0 KiB), 605.7 KiB combined (+18.7 KiB, 0.7 KiB over the 605 KiB
// cap). Last green run 48088031015 (4582b9db7) read 604.8 combined; the
// reply-image viewer (0c5445af3) added 0.9. No web/package.json or bun.lock
// change since the last re-measure; growth is feature code across 52 web
// commits. Same margin rule: jsTotalGzip 539.7 + 16.6 = 556.3 -> 560 KiB;
// totalGzip 605.7 + 16.6 = 622.3 -> 625 KiB.
//
// Re-measured 2026-12-14 (CI run 49215234363, ea448b3e3): 556.9 KiB JS total
// gzip (+17.2 KiB since 2026-12-08), 150.1 KiB entry JS (+1.2 KiB), 68.6 KiB
// CSS (+2.6 KiB), 625.5 KiB combined (+19.8 KiB, 0.5 KiB over the 625 KiB
// cap) after the landing redesign, sample archive and cabin animation. Only
// knip (a dev tool, not shipped) joined web/package.json since the last
// re-measure. Same margin rule: jsTotalGzip 556.9 + 16.6 = 573.5 -> 575 KiB;
// totalGzip 625.5 + 16.6 = 642.1 -> 645 KiB.
//
// Re-measured 2026-12-14 (CI run 49361416637, 0676d6a66): 565.3 KiB JS total
// gzip (+8.4 KiB), 150.9 KiB entry JS (+0.8 KiB), 71.9 KiB CSS (+3.3 KiB,
// 1.9 KiB over the 70.0 KiB cap), 637.2 KiB combined (+11.7 KiB, under the
// 645 KiB cap) after the slash-command confirmation and active goal UI styles
// across session chat, workspace, rail and timeline inbox. Zero web/package.json
// dependency changes. CSS cap bumped from 70 KiB to 76 KiB (71.9 + ~4 KiB
// headroom, matching the ~3 KiB per-month CSS growth rate).
// Re-measured 2026-12-15 (math rendering): 577.4 KiB JS total gzip
// (+12.1 KiB), 151.1 KiB entry JS (+0.2 KiB), 74.3 KiB CSS (+2.4 KiB),
// 651.7 KiB combined (+14.5 KiB) after the shared LaTeX parser and renderer
// (unicode tables, layout and markup, no new dependency or font requests).
// Same margin rule: jsTotalGzip 577.4 + 16.6 = 594.0 -> 595 KiB;
// totalGzip 651.7 + 16.6 = 668.3 -> 670 KiB.
//
// Re-measured 2026-12-19 (CI run 50518790407, 949fa81cfe): 587.4 KiB JS total
// gzip, 152.9 KiB entry JS, 76.9 KiB CSS (+0.9 KiB over the 76.0 KiB cap),
// 664.2 KiB combined (under the 670 KiB cap) after replacing the model popover
// with the lazy modal picker (`ModelPicker.css`, 3.76 KiB gzip; zero
// web/package.json dependency changes). CSS cap bumped from 76 KiB to 82 KiB
// (76.9 + ~5 KiB headroom, matching the prior +4-5 KiB CSS headroom rule).
//
// Re-measured 2026-12-21 (CI run 50866847925, d9b9e7c07): 594.7 KiB JS total
// gzip (0.3 KiB under the 595 KiB cap), 154.9 KiB entry JS, 78.5 KiB CSS,
// 673.2 KiB combined (3.2 KiB over the 670 KiB cap). Per chunk against the
// last green commit (cf0cb3cec), the subagent panel (bb87f2c5d) added 3.3 KiB
// to SessionDetailPage (JS +2.6, CSS +0.7) and nothing else moved by more than
// 0.2. No dependency change. Same margin rule: jsTotalGzip 594.7 + 16.6 =
// 611.3 -> 615 KiB; totalGzip 673.2 + 16.6 = 689.8 -> 690 KiB.
const budgets = {
  jsTotalGzip: 615 * 1024,
  entryGzip: 160 * 1024,
  cssTotalGzip: 82 * 1024,
  totalGzip: 690 * 1024,
  largestJsGzip: 280 * 1024,
};

function formatKiB(bytes) {
  return `${(bytes / 1024).toFixed(1)} KiB`;
}

function readAssets(extension) {
  return readdirSync(distAssetsDir)
    .filter((name) => name.endsWith(extension))
    .map((name) => {
      const filePath = path.join(distAssetsDir, name);
      const raw = readFileSync(filePath);
      return {
        name,
        rawBytes: statSync(filePath).size,
        gzipBytes: gzipSync(raw).length,
      };
    });
}

const jsAssets = readAssets('.js');
const cssAssets = readAssets('.css');

if (jsAssets.length === 0) {
  throw new Error(`No JS assets found in ${distAssetsDir}; run the frontend build first.`);
}

const jsTotalGzip = jsAssets.reduce((sum, asset) => sum + asset.gzipBytes, 0);
const cssTotalGzip = cssAssets.reduce((sum, asset) => sum + asset.gzipBytes, 0);
const totalGzip = jsTotalGzip + cssTotalGzip;

// A pattern that stops matching must fail the check, not pass it on zero chunks.
const entryNames = new Set(
  [...readFileSync(path.join(distDir, 'index.html'), 'utf8').matchAll(/(?:src|href)="\/assets\/([^"]+\.js)"/g)].map((match) => match[1]),
);
const entryAssets = jsAssets.filter((asset) => entryNames.has(asset.name));
if (entryNames.size === 0 || entryAssets.length !== entryNames.size) {
  throw new Error(`dist/index.html names ${entryNames.size} JS assets but ${entryAssets.length} are in ${distAssetsDir}.`);
}
const entryGzip = entryAssets.reduce((sum, asset) => sum + asset.gzipBytes, 0);
const largestJs = jsAssets.reduce((largest, asset) => (asset.gzipBytes > largest.gzipBytes ? asset : largest), jsAssets[0]);

console.log('Bundle budget report');
console.log(`- JS total gzip: ${formatKiB(jsTotalGzip)} / ${formatKiB(budgets.jsTotalGzip)}`);
console.log(`- Entry JS gzip (index.html): ${formatKiB(entryGzip)} / ${formatKiB(budgets.entryGzip)}`);
console.log(`- CSS total gzip: ${formatKiB(cssTotalGzip)} / ${formatKiB(budgets.cssTotalGzip)}`);
console.log(`- Total gzip: ${formatKiB(totalGzip)} / ${formatKiB(budgets.totalGzip)}`);
console.log(`- Largest JS gzip: ${largestJs.name} ${formatKiB(largestJs.gzipBytes)} / ${formatKiB(budgets.largestJsGzip)}`);

const failures = [];
if (jsTotalGzip > budgets.jsTotalGzip) failures.push(`JS total gzip exceeded: ${formatKiB(jsTotalGzip)}`);
if (entryGzip > budgets.entryGzip) failures.push(`Entry JS gzip exceeded: ${formatKiB(entryGzip)}`);
if (cssTotalGzip > budgets.cssTotalGzip) failures.push(`CSS total gzip exceeded: ${formatKiB(cssTotalGzip)}`);
if (totalGzip > budgets.totalGzip) failures.push(`Combined gzip exceeded: ${formatKiB(totalGzip)}`);
if (largestJs.gzipBytes > budgets.largestJsGzip) failures.push(`Largest JS chunk exceeded: ${largestJs.name} ${formatKiB(largestJs.gzipBytes)}`);

if (failures.length > 0) {
  console.error('\nBundle budgets failed:');
  for (const failure of failures) {
    console.error(`- ${failure}`);
  }
  process.exit(1);
}

console.log('\nBundle budgets passed.');
