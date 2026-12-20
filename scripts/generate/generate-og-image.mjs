// bun scripts/generate/generate-og-image.mjs
// Quantize the resulting social card with pngquant before committing.
import { chromium } from "../playwright-store-auto.mjs";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const web = new URL("../../web/", import.meta.url);
const data = (path, type) => `data:${type};base64,${readFileSync(new URL(path, web)).toString("base64")}`;
const out = fileURLToPath(new URL("public/og-image.png", web));
const html = `<!doctype html><html><head><meta charset="utf-8"/>
<style>
  @font-face { font-family: Fraunces; font-weight: 100 900;
    src: url("${data("public/fonts/fraunces-latin.woff2", "font/woff2")}"); }
  @font-face { font-family: Inter; font-weight: 100 900;
    src: url("${data("public/fonts/inter-latin.woff2", "font/woff2")}"); }
  body { margin: 0; color: #182d26; background: #f9f7ee; text-align: center; }
  h1 { font: 590 124px/1 Fraunces; letter-spacing: -.023em; margin: 40px 0 22px; }
  p { margin: 0; font: 440 34px/1.3 Inter; letter-spacing: -.02em; }
  h1 img { width: 106px; height: 106px; margin-right: 22px; vertical-align: -.08em; }
  body > img { width: 920px; margin-top: 6px; mix-blend-mode: multiply; }
</style></head>
<body>
  <h1><img src="${data("branding/longhouse-logo-master.svg", "image/svg+xml")}" alt="">Longhouse</h1>
  <p>Search your coding sessions across agents and machines.</p>
  <img src="${data("public/images/landing/longhouse.webp", "image/webp")}" alt="">
</body></html>`;

const browser = await chromium.launch();
try {
  const page = await browser.newPage({ viewport: { width: 1200, height: 630 } });
  await page.setContent(html);
  await page.evaluate(() => document.fonts.ready);
  await page.screenshot({ path: out });
  console.log(`Wrote ${out}`);
} finally {
  await browser.close();
}
